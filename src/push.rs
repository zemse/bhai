//! Alerts for a machine's devices: to whichever of them have an alert token, each one
//! once, and no device more than a few in a row. Whether a device should be told at all
//! (its mode, its quiet hours) is the caller's to decide.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::apns::{Client, Delivery, Notification};
use crate::attention::{Attention, Tell, decide};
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
/// Machines whose last frame is remembered.
const MACHINES: usize = 4096;
/// The least time between two Live Activity updates for a machine that change only how
/// many sessions work: Apple budgets them, and a session starts and stops often.
const ACTIVITY_GAP: Duration = Duration::from_secs(10);
/// Seconds from the Unix epoch to 2001, where Swift counts a `Date` from.
const REFERENCE_DATE: u64 = 978_307_200;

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
            urgent: true,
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

/// What a machine last said, and what its devices were last shown of it.
struct Heard {
    /// The keys of what waited, so only what is new is told.
    keys: HashSet<String>,
    /// How many of its sessions wait and work, as its link last said. None once that
    /// link is gone.
    counts: Option<(usize, usize)>,
    /// The counts last sent to Live Activities, and when.
    shown: Option<(usize, usize, Instant)>,
    at: Instant,
}

/// The counts for a machine's Live Activities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Activity {
    pub waiting: usize,
    pub working: usize,
    /// The riskiest of what waits.
    pub risk: Option<crate::risk::Level>,
    /// Whether more waits than was last shown, which is worth showing at once.
    pub urgent: bool,
}

/// What a frame calls for: an alert for some devices, the counts for all of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// By device id.
    pub alerts: Vec<(String, Alert)>,
    pub activity: Option<(Vec<String>, Activity)>,
}

#[derive(Default)]
pub(crate) struct Sender {
    pub store: Arc<Store>,
    apns: Option<Client>,
    /// By machine id and device id.
    recent: Mutex<HashMap<(String, String), Recent>>,
    /// By machine id.
    heard: Mutex<HashMap<String, Heard>>,
}

impl Sender {
    pub fn new(store: Arc<Store>, apns: Option<Client>) -> Self {
        Self {
            store,
            apns,
            recent: Mutex::default(),
            heard: Mutex::default(),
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

    /// What `machine`'s frame calls for, given what it said before. Each device the
    /// frame lists is told of what newly waits, by one alert however many are new, if
    /// its mode and quiet hours let the riskiest of them through; a device asleep is
    /// not told later of what it slept through. The counts go to Live Activities when
    /// they changed. Frames are planned in the order they came, so this does not wait:
    /// [`Sender::carry_out`] does the sending.
    pub fn plan(&self, machine: &str, frame: &Attention) -> Plan {
        let now = Instant::now();
        let mut heard = lock(&self.heard);
        if !heard.contains_key(machine) && heard.len() >= MACHINES {
            let oldest = heard
                .iter()
                .min_by_key(|(_, heard)| heard.at)
                .map(|(machine, _)| machine.clone());
            if let Some(oldest) = oldest {
                heard.remove(&oldest);
            }
        }
        let heard = heard.entry(machine.to_string()).or_insert_with(|| Heard {
            keys: HashSet::new(),
            counts: None,
            shown: None,
            at: now,
        });
        heard.at = now;
        heard.counts = Some((frame.waiting, frame.working));
        let mut new: Vec<(Alert, Option<crate::risk::Level>)> = frame
            .items
            .iter()
            .filter(|item| !heard.keys.contains(&item.key))
            .filter_map(|item| Some((Alert::waiting(&item.key, frame.waiting.max(1))?, item.risk)))
            .collect();
        // The riskiest first: it is the one a quiet device may still be told of.
        new.sort_by_key(|(_, risk)| std::cmp::Reverse(*risk));
        heard.keys = frame.items.iter().map(|item| item.key.clone()).collect();
        let mut plan = Plan::default();
        if self.apns.is_none() {
            return plan;
        }
        let mut devices: Vec<String> = Vec::new();
        for device in &frame.devices {
            if !devices.contains(device) {
                devices.push(device.clone());
            }
        }
        if let Some((alert, risk)) = new.first() {
            let unix = crate::e2e::now();
            for device in &devices {
                let Some(record) = self.store.device(machine, device) else {
                    continue;
                };
                let quiet = record.quiet.is_some_and(|quiet| quiet.covers(unix));
                if decide(record.mode, quiet, *risk) == Tell::Alert {
                    plan.alerts.push((device.clone(), alert.clone()));
                }
            }
        }
        let changed = match heard.shown {
            None => true,
            Some((waiting, working, at)) => {
                waiting != frame.waiting
                    || (working != frame.working && now.duration_since(at) >= ACTIVITY_GAP)
            }
        };
        if changed {
            let urgent = heard
                .shown
                .is_some_and(|(waiting, ..)| frame.waiting > waiting);
            heard.shown = Some((frame.waiting, frame.working, now));
            let activity = Activity {
                waiting: frame.waiting,
                working: frame.working,
                risk: frame.risk(),
                urgent,
            };
            plan.activity = Some((devices, activity));
        }
        plan
    }

    /// Send what [`Sender::plan`] decided.
    pub async fn carry_out(&self, machine: &str, plan: Plan) -> Outcome {
        let mut outcome = Outcome::default();
        for (device, alert) in plan.alerts {
            let one = self.alert(machine, &[device], &alert).await;
            outcome.sent += one.sent;
            outcome.duplicate += one.duplicate;
            outcome.limited += one.limited;
            outcome.unregistered += one.unregistered;
            outcome.gone += one.gone;
            outcome.failed += one.failed;
        }
        if let Some((devices, activity)) = plan.activity {
            self.activity(machine, &devices, &activity).await;
        }
        outcome
    }

    /// Update the Live Activity of each of `devices` that registered a token for one,
    /// and answer how many Apple took. The content state is the app's: `waiting`,
    /// `working`, the riskiest waiting approval's `risk` if any, and `updated` as
    /// Swift's default `Date` coding has it, seconds since 2001.
    pub async fn activity(&self, machine: &str, devices: &[String], activity: &Activity) -> usize {
        let Some(apns) = &self.apns else {
            return 0;
        };
        let now = crate::e2e::now();
        let mut state = json!({
            "waiting": activity.waiting,
            "working": activity.working,
            "updated": now.saturating_sub(REFERENCE_DATE),
        });
        if let Some(risk) = activity.risk {
            state["risk"] = json!(risk);
        }
        let notification = Notification {
            payload: json!({
                "aps": {"timestamp": now, "event": "update", "content-state": state},
            }),
            collapse: None,
            expires: now + HELD,
            urgent: activity.urgent,
        };
        let mut sent = 0;
        for device in devices {
            let token = self
                .store
                .device(machine, device)
                .and_then(|record| record.tokens.get(&Kind::Liveactivity).cloned());
            let Some(token) = token else {
                continue;
            };
            match apns.send(&token, Kind::Liveactivity, &notification).await {
                Delivery::Sent => sent += 1,
                Delivery::Gone => {
                    self.forget(machine, device, Kind::Liveactivity, token)
                        .await;
                }
                Delivery::Refused(status, reason) => {
                    eprintln!(
                        "bhai: relay: Apple refused a Live Activity update: {status} {reason}"
                    );
                }
                Delivery::Unreachable(error) => {
                    eprintln!("bhai: relay: Apple was not reached: {error}");
                }
            }
        }
        sent
    }

    /// How many of `machine`'s sessions wait and how many work, if its link said and
    /// is still there.
    pub fn heard(&self, machine: &str) -> Option<(usize, usize)> {
        lock(&self.heard)
            .get(machine)
            .and_then(|heard| heard.counts)
    }

    /// `machine`'s link is gone, and with it what is known of its counts. What it said
    /// waited is kept, so the same link back again alerts no one twice.
    pub fn left(&self, machine: &str) {
        if let Some(heard) = lock(&self.heard).get_mut(machine) {
            heard.counts = None;
        }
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

    fn frame(items: &[(&str, Option<crate::risk::Level>)], working: usize, ns: &[u8]) -> Attention {
        Attention {
            r#type: "attention".into(),
            waiting: items.len(),
            working,
            items: items
                .iter()
                .map(|(key, risk)| crate::attention::Item {
                    key: key.to_string(),
                    risk: *risk,
                })
                .collect(),
            devices: ns.iter().map(|n| device(*n)).collect(),
        }
    }

    #[tokio::test]
    async fn a_frame_tells_each_listed_device_once_of_what_is_new_as_its_mode_allows() {
        use crate::risk::Level::{High, Low};
        use crate::store::Quiet;
        let apns = mock::Apns::start().await;
        // 1 is away, 2 asleep, 3 in its quiet hours, 4 driving, 5 not listed.
        let sender = sender(&apns, &[1, 2, 3, 4, 5]);
        let set = |n: u8, mode: Mode, quiet: Option<Quiet>| {
            sender
                .store
                .update(&machine(), &device(n), |record| {
                    record.mode = mode;
                    record.quiet = quiet;
                })
                .unwrap();
        };
        // Quiet hours that hold now, whenever the test runs.
        let minute = (crate::e2e::now() / 60 % 1440) as u16;
        let around_now = Quiet {
            start: (minute + 1440 - 60) % 1440,
            end: (minute + 60) % 1440,
            offset: 0,
        };
        assert!(around_now.covers(crate::e2e::now()));
        set(2, Mode::Sleep, None);
        set(3, Mode::Desk, Some(around_now));
        set(4, Mode::Drive, None);
        let told = |plan: &Plan| -> Vec<String> {
            plan.alerts
                .iter()
                .map(|(device, _)| device.clone())
                .collect()
        };

        // Two wait, neither risky: the awake ones get one alert for both.
        let first = frame(&[("a", Some(Low)), ("b", None)], 1, &[1, 2, 3, 4]);
        let plan = sender.plan(&machine(), &first);
        assert_eq!(told(&plan), [device(1), device(4)]);
        assert!(
            plan.alerts
                .iter()
                .all(|(_, alert)| alert.body == "2 sessions need you")
        );
        assert_eq!(sender.carry_out(&machine(), plan).await.sent, 2);
        assert_eq!(apns.seen().len(), 2);
        assert_eq!(sender.heard(&machine()), Some((2, 1)));

        // The same again, as every heartbeat sends it, is nothing.
        assert_eq!(sender.plan(&machine(), &first), Plan::default());

        // A risky one gets through sleep and quiet hours, and is the one named.
        let second = frame(
            &[("a", Some(Low)), ("c", None), ("d", Some(High))],
            1,
            &[1, 2, 3, 4],
        );
        let plan = sender.plan(&machine(), &second);
        assert_eq!(told(&plan), [device(1), device(2), device(3), device(4)]);
        assert!(plan.alerts.iter().all(|(_, alert)| alert.key == "d"));
        assert_eq!(sender.carry_out(&machine(), plan).await.sent, 4);

        // One answered, none new: no alert. A key that is no key is passed over.
        let third = frame(
            &[("c", None), ("d", Some(High)), ("not a key", Some(High))],
            1,
            &[1],
        );
        assert!(sender.plan(&machine(), &third).alerts.is_empty());

        // Another machine's frame is its own, and reaches none of this one's devices
        // unless they registered for it too.
        let other = "cd".repeat(32);
        let plan = sender.plan(&other, &first);
        assert!(plan.alerts.is_empty());
        assert_eq!(sender.heard(&other), Some((2, 1)));

        // With no key to send with there is nothing to plan.
        let silent = Sender::default();
        assert_eq!(silent.plan(&machine(), &first), Plan::default());
        // The counts are still known, for a phone that asks, until the link goes.
        assert_eq!(silent.heard(&machine()), Some((2, 1)));
        silent.left(&machine());
        assert_eq!(silent.heard(&machine()), None);
        sender.left(&machine());
        assert_eq!(sender.heard(&machine()), None);
        assert_eq!(sender.plan(&machine(), &third), Plan::default());
    }

    #[tokio::test]
    async fn a_live_activity_follows_the_counts_and_not_every_flicker_of_work() {
        let apns = mock::Apns::start().await;
        let sender = sender(&apns, &[1, 2]);
        let live = |n: u8| format!("{n:02x}").repeat(80);
        for n in [1, 2] {
            sender
                .store
                .update(&machine(), &device(n), |record| {
                    record.tokens.remove(&Kind::Alert);
                    record.tokens.insert(
                        Kind::Liveactivity,
                        Token {
                            token: live(n),
                            env: Environment::Production,
                        },
                    );
                })
                .unwrap();
        }
        let high = Some(crate::risk::Level::High);
        // The first frame is shown, whatever it says.
        let plan = sender.plan(&machine(), &frame(&[], 2, &[1]));
        let (devices, activity) = plan.activity.clone().unwrap();
        assert_eq!(devices, [device(1)]);
        assert_eq!(
            (activity.waiting, activity.working, activity.urgent),
            (0, 2, false)
        );
        sender.carry_out(&machine(), plan).await;
        let seen = apns.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].token, live(1));
        assert_eq!(seen[0].header("apns-push-type"), "liveactivity");
        assert_eq!(
            seen[0].header("apns-topic"),
            "in.example.app.push-type.liveactivity"
        );
        assert_eq!(seen[0].header("apns-priority"), "5");
        let aps = &seen[0].body["aps"];
        assert_eq!(aps["event"], "update");
        assert!(crate::e2e::now().abs_diff(aps["timestamp"].as_u64().unwrap()) < 60);
        let state = aps["content-state"].as_object().unwrap();
        assert_eq!(
            (&state["waiting"], &state["working"]),
            (&json!(0), &json!(2))
        );
        assert!(!state.contains_key("risk"));
        let updated = state["updated"].as_u64().unwrap() + REFERENCE_DATE;
        assert!(crate::e2e::now().abs_diff(updated) < 60);

        // Only the work count moving, so soon after, is held back.
        assert_eq!(sender.plan(&machine(), &frame(&[], 3, &[1])).activity, None);
        // Something waiting is shown at once, urgently, with how risky it looks.
        let plan = sender.plan(&machine(), &frame(&[("a", high)], 3, &[1, 2]));
        let (_, activity) = plan.activity.clone().unwrap();
        assert!(activity.urgent);
        // No alert token, so the alert it also planned reaches no one.
        apns.answer(&live(2), 410, "Unregistered", 1);
        let outcome = sender.carry_out(&machine(), plan).await;
        assert_eq!((outcome.sent, outcome.unregistered), (0, 2));
        let seen = apns.seen();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[1].header("apns-priority"), "10");
        assert_eq!(
            seen[1].body["aps"]["content-state"],
            json!({"waiting": 1, "working": 3, "risk": "high",
                   "updated": seen[1].body["aps"]["content-state"]["updated"]})
        );
        // The activity that ended on the second phone is forgotten.
        assert_eq!(sender.store.device(&machine(), &device(2)), None);
        // Once the gap has passed, the work count is shown again.
        lock(&sender.heard).get_mut(&machine()).unwrap().shown =
            Some((1, 3, Instant::now() - ACTIVITY_GAP));
        let plan = sender.plan(&machine(), &frame(&[("a", high)], 1, &[1]));
        assert_eq!(
            plan.activity.map(|(_, activity)| activity.urgent),
            Some(false)
        );
    }
}
