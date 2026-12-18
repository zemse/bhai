//! Alerts for a machine's devices: to whichever of them have an alert token, each one
//! once, and no device more than a few in a row. Whether a device should be told at all
//! (its mode, its quiet hours) is the caller's to decide.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::apns::{Client, Delivery, Notification};
use crate::store::{Kind, Store, Token};

/// Alerts one device takes within [`WINDOW`].
const PER_WINDOW: usize = 10;
const WINDOW: Duration = Duration::from_secs(5 * 60);
/// How long an alert's key is remembered, so the same one is not sent twice.
const REMEMBERED: Duration = Duration::from_secs(60 * 60);
/// Keys remembered for one device.
const KEYS: usize = 256;
/// How long Apple may hold an alert for a phone that is off.
const HELD: u64 = 60 * 60;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// An alert that says only how many sessions wait: the relay knows nothing else of
/// them, and the phone reads the rest end to end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Alert {
    key: String,
    body: String,
}

impl Alert {
    /// `count` sessions of a machine need its owner. `key` names what is being said, so
    /// saying it again sends nothing: up to 64 of `A-Z a-z 0-9 . _ : -`, and nothing
    /// that says what a session is about, since Apple and the relay both read it.
    // Called by nothing yet: it is what the attention watcher sends.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn waiting(key: &str, count: usize) -> Option<Self> {
        let fits = (1..=64).contains(&key.len())
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".:_-".contains(c));
        fits.then(|| Self {
            key: key.to_string(),
            body: match count {
                1 => "1 session needs you".to_string(),
                count => format!("{count} sessions need you"),
            },
        })
    }

    /// What a phone asks for to see that pushes reach it.
    pub fn test() -> Self {
        Self {
            key: format!("test-{}", crate::server::mint()),
            body: "pushes from this relay reach this phone".to_string(),
        }
    }

    fn notification(&self, machine: &str) -> Notification {
        Notification {
            payload: json!({
                "aps": {
                    "alert": {"title": "bhai", "body": self.body},
                    "sound": "default",
                    "thread-id": machine,
                    "mutable-content": 1,
                },
                "machine": machine,
                "key": self.key,
            }),
            collapse: Some(self.key.clone()),
            expires: crate::e2e::now() + HELD,
        }
    }
}

/// What became of one alert, by device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub sent: usize,
    /// Already sent this key.
    pub duplicate: usize,
    /// Over the device's rate.
    pub limited: usize,
    /// No alert token registered.
    pub unregistered: usize,
    /// Apple no longer knows the token, which is now forgotten.
    pub gone: usize,
    /// Apple refused it or could not be reached.
    pub failed: usize,
}

/// What one device was sent lately.
#[derive(Default)]
struct Recent {
    sent: VecDeque<Instant>,
    keys: HashMap<String, Instant>,
}

impl Recent {
    fn prune(&mut self, now: Instant) {
        while self
            .sent
            .front()
            .is_some_and(|at| now.duration_since(*at) >= WINDOW)
        {
            self.sent.pop_front();
        }
        self.keys
            .retain(|_, at| now.duration_since(*at) < REMEMBERED);
    }
}

#[derive(Default)]
pub(crate) struct Sender {
    pub store: Arc<Store>,
    apns: Option<Client>,
    /// By machine id and device id.
    recent: Mutex<HashMap<(String, String), Recent>>,
}

impl Sender {
    pub fn new(store: Arc<Store>, apns: Option<Client>) -> Self {
        Self {
            store,
            apns,
            recent: Mutex::default(),
        }
    }

    /// Whether this relay has a key to send with.
    pub fn configured(&self) -> bool {
        self.apns.is_some()
    }

    /// Send `alert` to each of `devices` of `machine` that has an alert token. The
    /// machine says which devices: the relay cannot tell a revoked one from its
    /// certificate, so only ids the machine lists as paired belong here.
    pub async fn alert(&self, machine: &str, devices: &[String], alert: &Alert) -> Outcome {
        let mut outcome = Outcome::default();
        let Some(apns) = &self.apns else {
            outcome.failed = devices.len();
            return outcome;
        };
        let notification = alert.notification(machine);
        let mut done: Vec<&String> = Vec::new();
        for device in devices {
            if done.contains(&device) {
                continue;
            }
            done.push(device);
            let token = self
                .store
                .device(machine, device)
                .and_then(|record| record.tokens.get(&Kind::Alert).cloned());
            let Some(token) = token else {
                outcome.unregistered += 1;
                continue;
            };
            // The place is taken before the push leaves, so two calls with one key
            // cannot both send it.
            let key = (machine.to_string(), device.clone());
            {
                let now = Instant::now();
                let mut recent = lock(&self.recent);
                recent.retain(|_, recent| {
                    recent.prune(now);
                    !recent.sent.is_empty() || !recent.keys.is_empty()
                });
                let recent = recent.entry(key.clone()).or_default();
                if recent.keys.contains_key(&alert.key) {
                    outcome.duplicate += 1;
                    continue;
                }
                if recent.sent.len() >= PER_WINDOW || recent.keys.len() >= KEYS {
                    outcome.limited += 1;
                    continue;
                }
                recent.sent.push_back(now);
                recent.keys.insert(alert.key.clone(), now);
            }
            let delivered = match apns.send(&token, Kind::Alert, &notification).await {
                Delivery::Sent => {
                    outcome.sent += 1;
                    true
                }
                Delivery::Gone => {
                    outcome.gone += 1;
                    self.forget(machine, device, Kind::Alert, token).await;
                    false
                }
                Delivery::Refused(status, reason) => {
                    outcome.failed += 1;
                    eprintln!("bhai: relay: Apple refused an alert: {status} {reason}");
                    false
                }
                Delivery::Unreachable(error) => {
                    outcome.failed += 1;
                    eprintln!("bhai: relay: Apple was not reached: {error}");
                    false
                }
            };
            // What was not delivered may be tried again under the same key; its place
            // in the rate stays taken.
            if !delivered && let Some(recent) = lock(&self.recent).get_mut(&key) {
                recent.keys.remove(&alert.key);
            }
        }
        outcome
    }

    /// Drop a device's token of `kind`, unless it registered another since.
    async fn forget(&self, machine: &str, device: &str, kind: Kind, token: Token) {
        let store = Arc::clone(&self.store);
        let (machine, device) = (machine.to_string(), device.to_string());
        let dropped = tokio::task::spawn_blocking(move || {
            store.update(&machine, &device, |record| {
                if record.tokens.get(&kind) == Some(&token) {
                    record.tokens.remove(&kind);
                }
            })
        })
        .await;
        if !matches!(dropped, Ok(Ok(_))) {
            eprintln!("bhai: relay: could not forget a push token Apple no longer knows");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apns::mock;
    use crate::store::{Environment, Mode};

    fn machine() -> String {
        "ab".repeat(32)
    }

    fn device(n: u8) -> String {
        format!("{n:02x}").repeat(16)
    }

    fn token(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    /// A sender to `apns` whose devices `ns` each registered the alert token of their
    /// number.
    fn sender(apns: &mock::Apns, ns: &[u8]) -> Sender {
        let store = Arc::new(Store::default());
        for n in ns {
            store
                .update(&machine(), &device(*n), |record| {
                    record.tokens.insert(
                        Kind::Alert,
                        Token {
                            token: token(*n),
                            env: Environment::Production,
                        },
                    );
                })
                .unwrap();
        }
        Sender::new(store, Some(apns.client()))
    }

    #[tokio::test]
    async fn an_alert_reaches_each_listed_device_once_and_says_nothing_of_the_session() {
        let apns = mock::Apns::start().await;
        let sender = sender(&apns, &[1, 2, 3]);
        // A device with a record and no alert token.
        sender
            .store
            .update(&machine(), &device(4), |record| record.mode = Mode::Drive)
            .unwrap();
        let alert = Alert::waiting("approval:7", 2).unwrap();
        // 3 is registered and not listed, as a revoked device is; 9 is unknown.
        let listed = [device(1), device(2), device(1), device(4), device(9)];
        let outcome = sender.alert(&machine(), &listed, &alert).await;
        assert_eq!(
            outcome,
            Outcome {
                sent: 2,
                unregistered: 2,
                ..Outcome::default()
            }
        );
        let seen = apns.seen();
        let tokens: Vec<&str> = seen.iter().map(|seen| seen.token.as_str()).collect();
        assert_eq!(tokens, [token(1), token(2)]);
        let first = &seen[0];
        assert_eq!(first.header("apns-push-type"), "alert");
        assert_eq!(first.header("apns-topic"), mock::CONFIG.2);
        assert_eq!(first.header("apns-collapse-id"), "approval:7");
        let expires: u64 = first.header("apns-expiration").parse().unwrap();
        assert!(expires.abs_diff(crate::e2e::now() + HELD) < 60);
        assert_eq!(
            first.body,
            json!({
                "aps": {
                    "alert": {"title": "bhai", "body": "2 sessions need you"},
                    "sound": "default",
                    "thread-id": machine(),
                    "mutable-content": 1,
                },
                "machine": machine(),
                "key": "approval:7",
            })
        );

        // The same key again sends nothing; another key does.
        let again = sender.alert(&machine(), &listed[..2], &alert).await;
        assert_eq!(
            again,
            Outcome {
                duplicate: 2,
                ..Outcome::default()
            }
        );
        let next = Alert::waiting("approval:8", 1).unwrap();
        assert_eq!(sender.alert(&machine(), &listed[..1], &next).await.sent, 1);
        assert_eq!(apns.seen().len(), 3);
        assert_eq!(
            apns.seen()[2].body["aps"]["alert"]["body"],
            "1 session needs you"
        );

        // A key is a short name, never text.
        for key in ["", "has space", "ünï", &"k".repeat(65), "a/b"] {
            assert!(Alert::waiting(key, 1).is_none(), "{key}");
        }
        assert!(Alert::waiting(&"k".repeat(64), 1).is_some());
    }

    #[tokio::test]
    async fn a_device_takes_only_so_many_alerts_in_a_row() {
        let apns = mock::Apns::start().await;
        let sender = sender(&apns, &[1, 2]);
        let one = [device(1)];
        for n in 0..PER_WINDOW {
            let alert = Alert::waiting(&format!("k{n}"), 1).unwrap();
            assert_eq!(sender.alert(&machine(), &one, &alert).await.sent, 1);
        }
        let over = Alert::waiting("over", 1).unwrap();
        let both = [device(1), device(2)];
        assert_eq!(
            sender.alert(&machine(), &both, &over).await,
            Outcome {
                sent: 1,
                limited: 1,
                ..Outcome::default()
            }
        );
        assert_eq!(apns.seen().len(), PER_WINDOW + 1);
        // Once the window has passed, it takes them again.
        for at in &mut lock(&sender.recent)
            .get_mut(&(machine(), device(1)))
            .unwrap()
            .sent
        {
            *at -= WINDOW;
        }
        assert_eq!(sender.alert(&machine(), &one, &over).await.sent, 1);
    }

    #[tokio::test]
    async fn a_token_apple_no_longer_knows_is_forgotten_and_a_failure_may_be_retried() {
        let apns = mock::Apns::start().await;
        let sender = sender(&apns, &[1, 2, 3]);
        apns.answer(&token(1), 410, "Unregistered", 1);
        apns.answer(&token(2), 400, "BadDeviceToken", 1);
        apns.answer(&token(3), 503, "ServiceUnavailable", 1);
        let alert = Alert::waiting("a", 1).unwrap();
        let all = [device(1), device(2), device(3)];
        assert_eq!(
            sender.alert(&machine(), &all, &alert).await,
            Outcome {
                gone: 2,
                failed: 1,
                ..Outcome::default()
            }
        );
        // The two records held nothing else, so they are gone with their tokens.
        assert_eq!(sender.store.device(&machine(), &device(1)), None);
        assert_eq!(sender.store.device(&machine(), &device(2)), None);
        assert!(sender.store.device(&machine(), &device(3)).is_some());
        // The one Apple could not take goes again under the same key.
        assert_eq!(
            sender.alert(&machine(), &all, &alert).await,
            Outcome {
                sent: 1,
                unregistered: 2,
                ..Outcome::default()
            }
        );

        // A token registered while the push was out is not the one to forget.
        let fresh = Token {
            token: token(7),
            env: Environment::Production,
        };
        let stale = Token {
            token: token(3),
            env: Environment::Production,
        };
        let registered = fresh.clone();
        sender
            .store
            .update(&machine(), &device(3), move |record| {
                record.tokens.insert(Kind::Alert, registered);
            })
            .unwrap();
        sender
            .forget(&machine(), &device(3), Kind::Alert, stale)
            .await;
        let record = sender.store.device(&machine(), &device(3)).unwrap();
        assert_eq!(record.tokens.get(&Kind::Alert), Some(&fresh));

        // With no key the relay sends nothing.
        let silent = Sender::default();
        assert!(!silent.configured());
        assert_eq!(silent.alert(&machine(), &all, &alert).await.failed, 3);
    }
}
