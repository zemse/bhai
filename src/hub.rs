//! The daemon's one view of every live session: each session's `/card`, watched by
//! long-poll, merged into a list and a log of changes a phone (or the relay's push) can
//! follow with one request instead of one per session.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::http::{Method, StatusCode};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::machine::Machine;
use crate::{peers, server};

/// Changes the log keeps; a cursor older than these resyncs.
pub const RING: usize = 1000;
/// How often the supervisor reads the peer registry.
const SCAN: Duration = Duration::from_secs(1);
/// The pause before a watcher asks a session that did not answer again.
const RETRY: Duration = Duration::from_secs(1);

/// One change to the list, with its place in the log.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub seq: u64,
    #[serde(flatten)]
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    /// A session's card, new or changed, whole.
    Card { card: Value },
    /// A session that is no longer live.
    Removed { id: String },
}

/// The changes after a cursor, and the cursor to ask from next.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Changes {
    pub run: String,
    pub cursor: u64,
    pub events: Vec<Change>,
}

/// A cursor this hub cannot go on from: another run's, or one the log let go of.
/// Start again from [`Hub::cards`].
#[derive(Debug, Clone, PartialEq)]
pub struct Resync {
    pub run: String,
    pub seq: u64,
}

impl Resync {
    pub fn body(&self) -> Value {
        json!({
            "error": "that cursor is from another run of the daemon or older than its log; refetch /cards and follow from its cursor",
            "code": "resync",
            "run": self.run,
            "seq": self.seq,
        })
    }
}

#[derive(Default)]
struct Entry {
    /// The card as served, `id`, `attached` and `activity` included; none until the
    /// session first answers.
    card: Option<Value>,
    attached: bool,
}

#[derive(Default)]
struct Inner {
    sessions: BTreeMap<String, Entry>,
    log: VecDeque<Change>,
    seq: u64,
}

/// The cards, the log of their changes and a signal for each one.
pub struct Hub {
    /// Changes each run of the daemon from the last, so a cursor names its run.
    run: String,
    inner: Mutex<Inner>,
    wake: watch::Sender<u64>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            run: uuid::Uuid::new_v4().to_string(),
            inner: Mutex::default(),
            wake: watch::Sender::new(0),
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A card without the fields that move without anything a phone shows changing.
fn content(card: &Value) -> Value {
    let mut card = card.clone();
    if let Some(card) = card.as_object_mut() {
        card.remove("seq");
        card.remove("activity");
    }
    card
}

impl Hub {
    pub fn run(&self) -> &str {
        &self.run
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ticks with each change; pair it with [`Hub::since`] or use [`Hub::wait`].
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }

    /// Every card, by session id, with the cursor to follow them from.
    pub fn cards(&self) -> Value {
        let inner = self.lock();
        let cards: Vec<&Value> = inner
            .sessions
            .values()
            .filter_map(|entry| entry.card.as_ref())
            .collect();
        json!({ "run": self.run(), "cursor": inner.seq, "cards": cards })
    }

    /// The changes after `since` in `run`, at once.
    pub fn since(&self, run: &str, since: u64) -> Result<Changes, Resync> {
        let inner = self.lock();
        let resync = || Resync {
            run: self.run.clone(),
            seq: inner.seq,
        };
        let oldest = inner.log.front().map_or(inner.seq, |change| change.seq - 1);
        if run != self.run || since > inner.seq || since < oldest {
            return Err(resync());
        }
        let events: Vec<Change> = inner
            .log
            .iter()
            .filter(|change| change.seq > since)
            .cloned()
            .collect();
        Ok(Changes {
            run: self.run.clone(),
            cursor: events.last().map_or(since, |change| change.seq),
            events,
        })
    }

    /// As [`Hub::since`], waiting up to `wait` for the first change when there is none.
    pub async fn wait(&self, run: &str, since: u64, wait: Duration) -> Result<Changes, Resync> {
        let mut wake = self.subscribe();
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            wake.borrow_and_update();
            let changes = self.since(run, since)?;
            if !changes.events.is_empty() {
                return Ok(changes);
            }
            match tokio::time::timeout_at(deadline, wake.changed()).await {
                Ok(Ok(())) => continue,
                _ => return Ok(changes),
            }
        }
    }

    fn record(&self, inner: &mut Inner, kind: Kind) {
        inner.seq += 1;
        if inner.log.len() >= RING {
            inner.log.pop_front();
        }
        inner.log.push_back(Change {
            seq: inner.seq,
            kind,
        });
        self.wake.send_replace(inner.seq);
    }

    /// Session `id`'s card as its own `/card` answered it. A card that differs from the
    /// last only in `seq` is kept without a change in the log.
    pub fn put(&self, id: &str, mut card: Value) {
        let mut inner = self.lock();
        let entry = inner.sessions.entry(id.to_string()).or_default();
        card["id"] = json!(id);
        card["attached"] = json!(entry.attached);
        let old = entry.card.as_ref();
        let moved = old.is_none_or(|old| content(old) != content(&card));
        card["activity"] = match old {
            Some(old) if !moved => old["activity"].clone(),
            _ => json!(now()),
        };
        entry.card = Some(card.clone());
        if moved {
            self.record(&mut inner, Kind::Card { card });
        }
    }

    /// Whether a terminal is attached to session `id`, as the peer registry says.
    pub fn attach(&self, id: &str, attached: bool) {
        let mut inner = self.lock();
        let entry = inner.sessions.entry(id.to_string()).or_default();
        if entry.attached == attached {
            return;
        }
        entry.attached = attached;
        let Some(card) = entry.card.as_mut() else {
            return;
        };
        card["attached"] = json!(attached);
        card["activity"] = json!(now());
        let card = card.clone();
        self.record(&mut inner, Kind::Card { card });
    }

    /// Session `id` is gone.
    pub fn remove(&self, id: &str) {
        let mut inner = self.lock();
        let had = inner.sessions.remove(id).and_then(|entry| entry.card);
        if had.is_some() {
            self.record(&mut inner, Kind::Removed { id: id.to_string() });
        }
    }
}

/// A watcher's task, stopped when the supervisor lets it go.
struct Watcher(JoinHandle<()>);

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep one watcher per live session, reading the peer registry every second, and
/// drop the card of each session that leaves it.
pub async fn supervise(hub: Arc<Hub>, machine: Arc<Machine>) {
    let mut watchers: HashMap<String, Watcher> = HashMap::new();
    loop {
        if let Ok(live) = peers::list(machine.active()).await {
            let ids: HashSet<String> = live.iter().map(|info| info.id.clone()).collect();
            for info in live {
                hub.attach(&info.id, info.attached.unwrap_or(false));
                watchers.entry(info.id.clone()).or_insert_with(|| {
                    let task = watch(Arc::clone(&hub), Arc::clone(&machine), info.id);
                    Watcher(tokio::spawn(task))
                });
            }
            watchers.retain(|id, watcher| {
                let keep = ids.contains(id) && !watcher.0.is_finished();
                if !keep {
                    hub.remove(id);
                }
                keep
            });
        }
        tokio::time::sleep(SCAN).await;
    }
}

/// Long-poll session `id`'s card and hand each answer to the hub.
async fn watch(hub: Arc<Hub>, machine: Arc<Machine>, id: String) {
    let mut since: Option<u64> = None;
    loop {
        let query = since.map(|seq| format!("since={seq}&wait={}", server::POLL_WAIT));
        let (status, _, card, _) = machine
            .forward(
                &id,
                Method::GET,
                "card",
                query.as_deref(),
                "application/json",
                Bytes::new(),
            )
            .await;
        match card["seq"].as_u64() {
            Some(seq) if status == StatusCode::OK => {
                since = Some(seq);
                hub.put(&id, card);
            }
            _ => {
                since = None;
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(status: &str, seq: u64) -> Value {
        json!({ "title": "t", "status": status, "seq": seq })
    }

    fn kinds(changes: &Changes) -> Vec<(u64, &str)> {
        changes
            .events
            .iter()
            .map(|change| match &change.kind {
                Kind::Card { card } => (change.seq, card["status"].as_str().unwrap_or("")),
                Kind::Removed { .. } => (change.seq, "removed"),
            })
            .collect()
    }

    /// A change is logged once, a moved `seq` alone is not, and the served card carries
    /// the daemon's own fields.
    #[test]
    fn only_a_change_a_phone_would_see_is_logged() {
        let hub = Hub::default();
        let run = hub.run().to_string();
        hub.attach("a", true);
        hub.put("a", card("idle", 3));
        hub.put("a", card("idle", 4));
        hub.put("a", card("working", 5));
        hub.attach("a", true);
        hub.put("b", card("approval", 1));
        hub.remove("b");
        hub.remove("never-seen");
        let changes = hub.since(&run, 0).unwrap();
        assert_eq!(
            kinds(&changes),
            [(1, "idle"), (2, "working"), (3, "approval"), (4, "removed")]
        );
        assert_eq!(changes.cursor, 4);
        let cards = hub.cards();
        assert_eq!((&cards["run"], &cards["cursor"]), (&json!(run), &json!(4)));
        let a = &cards["cards"][0];
        assert_eq!(
            (&a["id"], &a["attached"], &a["seq"], &a["status"]),
            (&json!("a"), &json!(true), &json!(5), &json!("working"))
        );
        assert!(a["activity"].as_u64().unwrap() > 0);
        assert_eq!(cards["cards"].as_array().unwrap().len(), 1);
        // A terminal attaching is a change of its own.
        hub.attach("a", false);
        let attached = hub.since(&run, 4).unwrap();
        assert_eq!(kinds(&attached), [(5, "working")]);
        let json = serde_json::to_value(&attached.events[0]).unwrap();
        assert_eq!(json["type"], "card");
        assert_eq!(json["card"]["attached"], false);
        let removed = serde_json::to_value(&changes.events[3]).unwrap();
        assert_eq!(removed, json!({"seq": 4, "type": "removed", "id": "b"}));
    }

    #[test]
    fn another_run_a_future_cursor_and_one_past_the_log_resync() {
        let hub = Hub::default();
        let run = hub.run().to_string();
        assert_eq!(hub.since(&run, 0).unwrap().events, []);
        hub.put("a", card("idle", 1));
        assert_eq!(
            hub.since("other", 0),
            Err(Resync {
                run: run.clone(),
                seq: 1
            })
        );
        assert!(hub.since(&run, 2).is_err());
        for n in 0..RING as u64 {
            hub.put("a", card(&format!("s{n}"), n + 2));
        }
        assert!(hub.since(&run, 0).is_err());
        let kept = hub.since(&run, 1).unwrap();
        assert_eq!(kept.events.len(), RING);
        assert_eq!(kept.cursor, RING as u64 + 1);
    }

    #[tokio::test]
    async fn a_wait_ends_with_the_next_change_or_empty() {
        let hub = Arc::new(Hub::default());
        let run = hub.run().to_string();
        let quiet = hub.wait(&run, 0, Duration::from_millis(50)).await.unwrap();
        assert_eq!((quiet.cursor, quiet.events.len()), (0, 0));
        let waiting = {
            let (hub, run) = (Arc::clone(&hub), run.clone());
            tokio::spawn(async move { hub.wait(&run, 0, Duration::from_secs(10)).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished());
        hub.put("a", card("working", 1));
        let woke = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(kinds(&woke), [(1, "working")]);
    }
}
