//! Prompt cache guard: every request of a conversation must be an append-only
//! extension of the one before it, or the cached prefix is lost. The monitor then
//! checks that the server actually served the prefix from its cache.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};

use crate::client::Usage;

/// The request fields that must stay byte-identical for the life of a conversation.
const FIXED: [&str; 9] = [
    "model",
    "reasoning",
    "prompt_cache_key",
    "instructions",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "include",
    "store",
];

/// Why a request would miss the cached prefix of the one before it.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct CacheBreak {
    /// The first differing field, or `input[i]` for a history item.
    pub field: String,
    pub detail: String,
}

/// A request `--strict-cache` refused, carrying the break so the UI can still show it.
#[derive(Debug)]
pub struct Refused(pub CacheBreak);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cache break: {} ({})", self.0.field, self.0.detail)
    }
}

impl std::error::Error for Refused {}

/// The break behind a strict-mode refusal, if that is what `e` is.
pub fn refused(e: &anyhow::Error) -> Option<&CacheBreak> {
    e.downcast_ref::<Refused>().map(|r| &r.0)
}

/// A request body, serialized piecewise so the next one can be compared cheaply.
struct Recorded {
    fixed: Vec<String>,
    input: Vec<String>,
}

/// Remembers one conversation's last request body and checks the next against it.
pub struct CacheGuard {
    conversation: String,
    previous: Option<Recorded>,
    /// Where breaks are appended as JSONL, if anywhere.
    log: Option<PathBuf>,
    strict: bool,
}

impl CacheGuard {
    pub fn new(conversation: impl Into<String>, log: Option<PathBuf>, strict: bool) -> Self {
        Self {
            conversation: conversation.into(),
            previous: None,
            log,
            strict,
        }
    }

    pub fn strict(&self) -> bool {
        self.strict
    }

    /// Check `body` before it is sent and remember it. A break is logged and returned;
    /// in strict mode it is an error instead and `body` is not remembered.
    pub fn check(&mut self, body: &Value) -> Result<Option<CacheBreak>> {
        let next = record(body);
        let found = self.previous.as_ref().and_then(|prev| compare(prev, &next));
        if let Some(found) = &found {
            if let Some(path) = &self.log
                && let Err(e) = self.append(path, found)
            {
                eprintln!("bhai: cache log: {e:#}");
            }
            if self.strict {
                return Err(Refused(found.clone()).into());
            }
        }
        self.previous = Some(next);
        Ok(found)
    }

    /// Remember `body` as sent without checking it, for a conversation resumed from disk.
    pub fn seed(&mut self, body: &Value) {
        self.previous = Some(record(body));
    }

    /// Forget the last request, for a break that is intended, such as a compaction.
    pub fn reset(&mut self, reason: &str) {
        if self.previous.take().is_some()
            && let Some(path) = &self.log
        {
            let reset = CacheBreak {
                field: "reset".to_string(),
                detail: reason.to_string(),
            };
            let _ = self.append(path, &reset);
        }
    }

    fn append(&self, path: &Path, found: &CacheBreak) -> Result<()> {
        if let Some(dir) = path.parent() {
            crate::sessions::private_dir(dir)?;
        }
        let line = json!({
            "timestamp": chrono::Local::now().to_rfc3339(),
            "conversation": self.conversation,
            "field": found.field,
            "detail": found.detail,
        });
        let mut file = crate::sessions::private_append(path)
            .with_context(|| format!("could not open {}", path.display()))?;
        writeln!(file, "{line}")?;
        Ok(())
    }
}

/// Prompts shorter than this many tokens are never cached.
pub const MIN_CACHED: u64 = 1024;
/// Cached prefixes grow in steps of this many tokens.
const CACHE_STEP: u64 = 128;
/// A call this long after the previous one was sent may find its prefix evicted: what
/// OpenAI says a prefix typically lasts after its last write or reuse. The Codex backend
/// was measured keeping one for an hour, but nothing promises that.
pub const CACHE_TTL: Duration = Duration::from_secs(30 * 60);
/// The cache counts down on the status bar for its last this long.
pub const CACHE_WARNING: Duration = Duration::from_secs(5 * 60);
/// A hit ratio below this is a miss.
const MISS_RATIO: f64 = 0.5;
/// A call sending fewer tokens than this is never judged: the backend takes about ten
/// calls to materialise a cache for a small prefix, so its misses mean nothing.
pub const WARMUP: u64 = 2048;
/// The opening calls of a conversation are never judged, for the same reason.
const WARMUP_CALLS: u64 = 5;
/// Consecutive judged misses that warn.
pub const MAX_MISSES: usize = 8;

/// How much of one call's input the cache was expected to serve, and how much it did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct Hit {
    /// `None` when the call was not judged.
    pub expected_cached: Option<u64>,
    /// Cached over expected tokens, when judged.
    pub hit_ratio: Option<f64>,
}

impl Hit {
    pub fn miss(&self) -> bool {
        self.hit_ratio.is_some_and(|r| r < MISS_RATIO)
    }
}

/// The tokens a call can expect from the cache when the previous call sent `input`.
pub fn expected_cached(input: u64) -> u64 {
    if input < MIN_CACHED {
        return 0;
    }
    input / CACHE_STEP * CACHE_STEP
}

/// A moment on both clocks. On macOS `Instant` stops while the machine sleeps, which
/// the backend's cache lifetime does not, and the wall clock can step backwards, so a
/// span between two stamps is the longer of the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub instant: Instant,
    pub wall: SystemTime,
}

impl Stamp {
    pub fn now() -> Self {
        Self {
            instant: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// How long after `earlier` this is, zero when it is not after it.
    pub fn since(self, earlier: Stamp) -> Duration {
        let wall = self.wall.duration_since(earlier.wall).unwrap_or_default();
        self.instant
            .saturating_duration_since(earlier.instant)
            .max(wall)
    }

    pub fn elapsed(self) -> Duration {
        Stamp::now().since(self)
    }
}

impl std::ops::Add<Duration> for Stamp {
    type Output = Stamp;
    fn add(self, d: Duration) -> Stamp {
        Stamp {
            instant: self.instant + d,
            wall: self.wall + d,
        }
    }
}

impl std::ops::Sub<Duration> for Stamp {
    type Output = Stamp;
    fn sub(self, d: Duration) -> Stamp {
        Stamp {
            instant: self.instant - d,
            wall: self.wall - d,
        }
    }
}

/// Judges each call of one conversation against the cache the previous call left.
#[derive(Debug, Default)]
pub struct CacheMonitor {
    /// The previous call's input tokens and when it finished.
    previous: Option<(u64, Stamp)>,
    /// The previous call's cached tokens.
    cached: Option<u64>,
    /// When the current call was sent, and whether its request broke the cache.
    sent: Option<(Stamp, bool)>,
    /// When the latest call was sent, which is when the backend last wrote or reused the
    /// conversation's cached prefix.
    last_sent: Option<Stamp>,
    /// When a call beside the conversation's own, like a summary, last read its prefix.
    read: Option<Stamp>,
    /// A resumed conversation's last call before this process made one: when it was
    /// resumed and how long the call had been idle by then. Kept as a span, not an
    /// earlier stamp, whose `Instant` may be before the clock's start.
    resumed: Option<(Stamp, Duration)>,
    /// The input a resumed or switched conversation's next call reads, before a call says.
    estimated_input: Option<u64>,
    /// The effort changed on a model that caches per effort, so the next call misses.
    effort: bool,
    /// The model changed, so the next call reads a cache of its own that is cold.
    model: bool,
    /// Calls finished so far, including the ones too small to judge.
    calls: u64,
    misses: usize,
}

impl CacheMonitor {
    /// Note a request going out, with the guard's verdict on it.
    pub fn sent(&mut self, found: Option<&CacheBreak>, now: Stamp) {
        self.sent = Some((now, found.is_some()));
        self.last_sent = Some(now);
        self.effort = false;
        self.model = false;
    }

    /// Note a conversation resumed at `now` whose last call was `idle` before, and which
    /// reads about `input` tokens.
    pub fn resumed(&mut self, idle: Duration, input: u64, now: Stamp) {
        self.resumed = Some((now, idle));
        self.estimated_input = Some(input);
    }

    /// The input a resumed or switched conversation reads, until its first call reports one.
    pub fn estimated_input(&self) -> Option<u64> {
        self.estimated_input
    }

    /// The effort changed on a model that caches per effort: the next call misses
    /// whatever it sends, and is not judged.
    pub fn effort_change(&mut self) {
        self.forget();
        self.effort = true;
    }

    /// Whether the next call misses because the effort changed.
    pub fn effort_changed(&self) -> bool {
        self.effort
    }

    /// A monitor for a conversation that moved to another model, whose next call misses
    /// whatever it sends and reads about `input` tokens.
    pub fn model_changed_to(input: u64) -> Self {
        Self {
            estimated_input: Some(input),
            model: true,
            ..Self::default()
        }
    }

    /// Whether the next call misses because the model changed.
    pub fn model_changed(&self) -> bool {
        self.model
    }

    /// When the latest call was sent, while what it cached is still the conversation's.
    pub fn last_sent(&self) -> Option<Stamp> {
        self.last_sent
    }

    /// Note a call that read the conversation's prefix without being one of its turns,
    /// which keeps the prefix cached all the same.
    pub fn read(&mut self, now: Stamp) {
        self.read = Some(now);
    }

    /// Whether the cache the conversation's calls left has lapsed by `now`, so the next
    /// call misses whatever it sends. False when no call is known to have cached one.
    pub fn cold(&self, now: Stamp) -> bool {
        let idle = [self.last_sent, self.read]
            .into_iter()
            .flatten()
            .map(|at| now.since(at))
            .min()
            .or_else(|| self.resumed.map(|(at, idle)| idle + now.since(at)));
        idle.is_some_and(|idle| idle >= CACHE_TTL)
    }

    /// Judge a finished call. Only a call sent within the cache lifetime of the previous
    /// one, with a clean request and an expected prefix, is judged.
    pub fn observe(&mut self, usage: &Usage, now: Stamp) -> Hit {
        let (at, broke) = self.sent.take().unwrap_or((now, false));
        let expected = self
            .previous
            .filter(|(_, done)| !broke && at.since(*done) < CACHE_TTL)
            .map(|(input, _)| expected_cached(input))
            .filter(|expected| *expected > 0);
        self.previous = Some((usage.input, now));
        self.calls += 1;
        // A cached count the backend is holding fixed while the input grows is stale,
        // not a miss; only one that stopped growing as well counts against the streak.
        let grew = self
            .cached
            .replace(usage.cached)
            .is_some_and(|before| usage.cached > before);
        let hit = Hit {
            expected_cached: expected,
            hit_ratio: expected.map(|e| usage.cached as f64 / e as f64),
        };
        if hit.hit_ratio.is_some() && self.calls > WARMUP_CALLS && usage.input >= WARMUP {
            if hit.miss() && !grew {
                self.misses += 1;
            } else {
                self.misses = 0;
            }
        }
        hit
    }

    /// The next call reads a cold cache on purpose, so it is not judged.
    pub fn forget(&mut self) {
        self.previous = None;
        self.last_sent = None;
        self.read = None;
        self.resumed = None;
    }

    /// Whether enough judged calls missed in a row to warn about.
    pub fn tripped(&self) -> bool {
        self.misses >= MAX_MISSES
    }

    /// The warning has been given; count misses afresh.
    pub fn resume(&mut self) {
        self.misses = 0;
    }
}

fn record(body: &Value) -> Recorded {
    let text = |v: &Value| serde_json::to_string(v).unwrap_or_default();
    Recorded {
        fixed: FIXED
            .iter()
            .map(|f| body.get(*f).map(text).unwrap_or_default())
            .collect(),
        input: body
            .get("input")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(text).collect())
            .unwrap_or_default(),
    }
}

/// The first way `next` fails to extend `prev`, if any.
fn compare(prev: &Recorded, next: &Recorded) -> Option<CacheBreak> {
    for ((field, a), b) in FIXED.iter().zip(&prev.fixed).zip(&next.fixed) {
        if a != b {
            return Some(CacheBreak {
                field: field.to_string(),
                detail: difference(a, b),
            });
        }
    }
    if next.input.len() < prev.input.len() {
        return Some(CacheBreak {
            field: "input".to_string(),
            detail: format!(
                "shrank from {} to {} items",
                prev.input.len(),
                next.input.len()
            ),
        });
    }
    prev.input
        .iter()
        .zip(&next.input)
        .position(|(a, b)| a != b)
        .map(|i| CacheBreak {
            field: format!("input[{i}]"),
            detail: difference(&prev.input[i], &next.input[i]),
        })
}

fn difference(a: &str, b: &str) -> String {
    let at = a
        .bytes()
        .zip(b.bytes())
        .position(|(x, y)| x != y)
        .unwrap_or(a.len().min(b.len()));
    format!(
        "{} bytes, was {}, first difference at byte {at}",
        b.len(),
        a.len()
    )
}

/// The longest a call waits for another call on its cache key to write the prefix.
pub const STAGGER_CAP: Duration = Duration::from_secs(5);

/// Calls in flight per prompt cache key, so a call that would write a prefix another
/// call is still writing waits for that one to start answering instead. Children of one
/// identity share a key, so a fan-out would otherwise write the same prefix cold N times.
#[derive(Default)]
pub struct Stagger {
    keys: std::sync::Mutex<std::collections::HashMap<String, Slot>>,
}

#[derive(Default)]
struct Slot {
    in_flight: usize,
    /// When a call on this key last started answering, by which point its prefix is written.
    warm: Option<tokio::time::Instant>,
    woken: std::sync::Arc<tokio::sync::Notify>,
}

/// One call's place in a [`Stagger`], given up when dropped.
pub struct Held {
    stagger: std::sync::Arc<Stagger>,
    key: String,
    warmed: bool,
}

impl Stagger {
    /// Take a place for a call on `key`, first waiting up to [`STAGGER_CAP`] when another
    /// call on it is in flight and nothing has warmed it yet.
    pub async fn hold(self: &std::sync::Arc<Self>, key: &str) -> Held {
        let woken;
        let (held, notified) = {
            let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
            let slot = keys.entry(key.to_string()).or_default();
            woken = slot.woken.clone();
            // Made before the check, so a warm that lands after it still wakes this call.
            let notified = woken.notified();
            let fresh = slot.warm.is_some_and(|at| at.elapsed() < CACHE_TTL);
            let cold = slot.in_flight > 0 && !fresh;
            slot.in_flight += 1;
            let held = Held {
                stagger: self.clone(),
                key: key.to_string(),
                warmed: false,
            };
            (held, cold.then_some(notified))
        };
        if let Some(notified) = notified {
            let _ = tokio::time::timeout(STAGGER_CAP, notified).await;
        }
        held
    }

    fn wake(&self, key: &str, warm: bool) {
        let mut keys = self.keys.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = keys.get_mut(key) {
            if warm {
                slot.warm = Some(tokio::time::Instant::now());
            } else {
                slot.in_flight = slot.in_flight.saturating_sub(1);
            }
            slot.woken.notify_waiters();
        }
    }
}

impl Held {
    /// The call started answering: whoever waits on its key can go.
    pub fn warm(&mut self) {
        if !std::mem::replace(&mut self.warmed, true) {
            self.stagger.wake(&self.key, true);
        }
    }
}

impl Drop for Held {
    // A call that failed before it warmed lets its waiters go rather than leave them to
    // the cap.
    fn drop(&mut self) {
        self.stagger.wake(&self.key, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(text: &str) -> Value {
        json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] })
    }

    fn body(instructions: &str, tools: Vec<Value>, input: &[Value]) -> Value {
        crate::client::request_body("m", "medium", "key", instructions, &tools, input)
    }

    fn tools() -> Vec<Value> {
        vec![json!({ "type": "function", "name": "bash" })]
    }

    fn guard() -> CacheGuard {
        CacheGuard::new("c1", None, false)
    }

    fn field(found: Option<CacheBreak>) -> String {
        found.expect("a break").field
    }

    #[test]
    fn appending_to_the_input_is_clean() {
        let mut guard = guard();
        let one = [message("a")];
        let two = [message("a"), message("b"), message("c")];
        assert_eq!(guard.check(&body("i", tools(), &one)).unwrap(), None);
        assert_eq!(guard.check(&body("i", tools(), &two)).unwrap(), None);
    }

    #[test]
    fn a_retry_of_the_same_body_is_clean() {
        let mut guard = guard();
        let same = body("i", tools(), &[message("a")]);
        assert_eq!(guard.check(&same).unwrap(), None);
        assert_eq!(guard.check(&same).unwrap(), None);
    }

    #[test]
    fn changed_instructions_break() {
        let mut guard = guard();
        guard.check(&body("i", tools(), &[])).unwrap();
        let found = guard.check(&body("j", tools(), &[])).unwrap().unwrap();
        assert_eq!(found.field, "instructions");
        assert!(
            found.detail.contains("first difference at byte 1"),
            "{found:?}"
        );
    }

    #[test]
    fn changed_tools_break() {
        let mut guard = guard();
        guard.check(&body("i", tools(), &[])).unwrap();
        let mut more = tools();
        more.push(json!({ "type": "function", "name": "read" }));
        assert_eq!(field(guard.check(&body("i", more, &[])).unwrap()), "tools");
    }

    #[test]
    fn a_mutated_earlier_item_breaks() {
        let mut guard = guard();
        guard
            .check(&body("i", tools(), &[message("a"), message("b")]))
            .unwrap();
        let edited = [message("a"), message("B"), message("c")];
        assert_eq!(
            field(guard.check(&body("i", tools(), &edited)).unwrap()),
            "input[1]"
        );
    }

    #[test]
    fn a_removed_item_breaks() {
        let mut guard = guard();
        guard
            .check(&body("i", tools(), &[message("a"), message("b")]))
            .unwrap();
        let found = guard.check(&body("i", tools(), &[message("b")])).unwrap();
        assert_eq!(field(found), "input");
    }

    #[test]
    fn the_break_is_logged_and_clears_on_the_next_clean_call() {
        let dir = std::env::temp_dir().join(format!("bhai-cache-{}", uuid::Uuid::new_v4()));
        let path = dir.join("debug").join("cache.jsonl");
        let mut guard = CacheGuard::new("c1", Some(path.clone()), false);
        guard.check(&body("i", tools(), &[])).unwrap();
        assert!(guard.check(&body("j", tools(), &[])).unwrap().is_some());
        let one = [message("a")];
        assert_eq!(guard.check(&body("j", tools(), &one)).unwrap(), None);

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["conversation"], "c1");
        assert_eq!(lines[0]["field"], "instructions");
        assert!(lines[0]["timestamp"].is_string());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn strict_mode_errors_and_keeps_the_last_sent_body() {
        let mut guard = CacheGuard::new("c1", None, true);
        guard.check(&body("i", tools(), &[])).unwrap();
        let err = guard.check(&body("j", tools(), &[])).unwrap_err();
        assert!(
            err.to_string().contains("cache break: instructions"),
            "{err}"
        );
        // The break survives the error, so the status bar can show it too.
        assert_eq!(
            refused(&err).map(|f| f.field.as_str()),
            Some("instructions")
        );
        assert_eq!(guard.check(&body("i", tools(), &[])).unwrap(), None);
    }

    fn usage(input: u64, cached: u64) -> Usage {
        Usage {
            input,
            cached,
            ..Usage::default()
        }
    }

    /// Send and finish one call a second after `at`; returns the call's end.
    fn call(monitor: &mut CacheMonitor, at: Stamp, u: Usage, broke: bool) -> (Hit, Stamp) {
        let found = broke.then(|| CacheBreak {
            field: "tools".to_string(),
            detail: String::new(),
        });
        monitor.sent(found.as_ref(), at);
        let done = at + Duration::from_secs(1);
        (monitor.observe(&u, done), done)
    }

    #[test]
    fn expected_cache_rounds_down_to_whole_steps() {
        assert_eq!(expected_cached(1023), 0);
        assert_eq!(expected_cached(1024), 1024);
        assert_eq!(expected_cached(1300), 1280);
        assert_eq!(expected_cached(6672), 6656);
    }

    #[test]
    fn a_hit_is_judged_and_the_first_call_is_not() {
        let mut monitor = CacheMonitor::default();
        let (first, t) = call(&mut monitor, Stamp::now(), usage(2000, 0), false);
        assert_eq!(first, Hit::default());
        let (hit, _) = call(&mut monitor, t, usage(2100, 1920), false);
        assert_eq!(hit.expected_cached, Some(1920));
        assert_eq!(hit.hit_ratio, Some(1.0));
        assert!(!hit.miss());
    }

    #[test]
    fn a_miss_is_below_half() {
        let mut monitor = CacheMonitor::default();
        let (_, t) = call(&mut monitor, Stamp::now(), usage(2000, 0), false);
        let (hit, _) = call(&mut monitor, t, usage(2100, 128), false);
        assert!(hit.miss(), "{hit:?}");
        assert!(!monitor.tripped());
    }

    #[test]
    fn an_idle_gap_a_break_or_a_small_prompt_is_not_judged() {
        let mut monitor = CacheMonitor::default();
        let (_, t) = call(&mut monitor, Stamp::now(), usage(2000, 0), false);
        let (idle, t) = call(&mut monitor, t + CACHE_TTL, usage(2000, 0), false);
        assert_eq!(idle, Hit::default());
        let (broke, t) = call(&mut monitor, t, usage(2000, 0), true);
        assert_eq!(broke, Hit::default());
        let (_, t) = call(&mut monitor, t, usage(1000, 0), false);
        let (small, _) = call(&mut monitor, t, usage(1100, 0), false);
        assert_eq!(small, Hit::default());
    }

    #[test]
    fn the_cache_is_cold_a_lifetime_after_the_last_call_that_read_it() {
        let mut monitor = CacheMonitor::default();
        let t = Stamp::now();
        assert!(!monitor.cold(t + CACHE_TTL), "no call cached anything");
        monitor.sent(None, t);
        assert!(!monitor.cold(t + CACHE_TTL - Duration::from_secs(1)));
        assert!(monitor.cold(t + CACHE_TTL));
        // A summary call read the prefix later, which kept it.
        monitor.read(t + Duration::from_secs(60));
        assert!(!monitor.cold(t + CACHE_TTL));
        assert!(monitor.cold(t + CACHE_TTL + Duration::from_secs(60)));
        monitor.forget();
        assert!(!monitor.cold(t + 2 * CACHE_TTL));
    }

    #[test]
    fn a_span_is_the_longer_of_the_two_clocks() {
        let t = Stamp::now();
        let minute = Duration::from_secs(60);
        // The machine slept: the wall clock went on and `Instant` did not.
        let woke = Stamp {
            instant: t.instant + minute,
            wall: t.wall + CACHE_TTL,
        };
        assert_eq!(woke.since(t), CACHE_TTL);
        // The wall clock stepped back.
        let stepped = Stamp {
            instant: t.instant + minute,
            wall: t.wall - CACHE_TTL,
        };
        assert_eq!(stepped.since(t), minute);
        assert_eq!(t.since(woke), Duration::ZERO);
    }

    #[test]
    fn the_cache_lapses_while_the_machine_sleeps() {
        let t = Stamp::now();
        let mut monitor = CacheMonitor::default();
        monitor.sent(None, t);
        let woke = Stamp {
            instant: t.instant + Duration::from_secs(1),
            wall: t.wall + CACHE_TTL,
        };
        assert!(monitor.cold(woke));
        let mut monitor = CacheMonitor::default();
        monitor.resumed(CACHE_TTL / 2, 50_000, t);
        assert!(monitor.cold(woke));
    }

    #[test]
    fn a_resumed_conversation_counts_the_idle_time_before_it_was_resumed() {
        let t = Stamp::now();
        let minute = Duration::from_secs(60);
        // A week is further back than the clock may reach.
        let mut monitor = CacheMonitor::default();
        monitor.resumed(Duration::from_secs(7 * 24 * 3600), 50_000, t);
        assert!(monitor.cold(t));
        assert_eq!(monitor.estimated_input(), Some(50_000));
        let mut monitor = CacheMonitor::default();
        monitor.resumed(CACHE_TTL - 2 * minute, 50_000, t);
        assert!(!monitor.cold(t + minute));
        assert!(monitor.cold(t + 2 * minute));
        // A call made since is what counts.
        monitor.sent(None, t + minute);
        assert!(!monitor.cold(t + 2 * minute));
    }

    #[test]
    fn an_effort_change_holds_until_the_next_call() {
        let t = Stamp::now();
        let mut monitor = CacheMonitor::default();
        monitor.sent(None, t);
        monitor.effort_change();
        assert!(monitor.effort_changed());
        assert!(monitor.last_sent().is_none(), "the next call is not judged");
        monitor.sent(None, t);
        assert!(!monitor.effort_changed());
    }

    #[test]
    fn a_model_change_holds_until_the_next_call() {
        let t = Stamp::now();
        let mut monitor = CacheMonitor::model_changed_to(50_000);
        assert!(monitor.model_changed());
        assert_eq!(monitor.estimated_input(), Some(50_000));
        assert!(!monitor.cold(t), "no call of this model cached anything");
        monitor.sent(None, t);
        assert!(!monitor.model_changed());
    }

    #[test]
    fn a_forgotten_call_is_not_judged() {
        let mut monitor = CacheMonitor::default();
        let (_, t) = call(&mut monitor, Stamp::now(), usage(2000, 0), false);
        monitor.forget();
        let (cold, t) = call(&mut monitor, t, usage(2100, 0), false);
        assert_eq!(cold, Hit::default());
        let (hit, _) = call(&mut monitor, t, usage(2200, 2048), false);
        assert_eq!(hit.hit_ratio, Some(1.0));
    }

    /// Every judged call of `usages` in order, counting the warnings it raises.
    fn run(usages: &[(u64, u64)]) -> usize {
        let mut monitor = CacheMonitor::default();
        let mut t = Stamp::now();
        let mut warnings = 0;
        for (input, cached) in usages {
            t = call(&mut monitor, t, usage(*input, *cached), false).1;
            if monitor.tripped() {
                warnings += 1;
                monitor.resume();
            }
        }
        warnings
    }

    /// One large-prefix call per judged miss, plus the warm-up ones that are not judged.
    fn stalled(calls: usize) -> Vec<(u64, u64)> {
        vec![(8000, 0); WARMUP_CALLS as usize + calls]
    }

    /// The real per-call usage of a session on a small prefix: the backend takes ten
    /// calls to cache it, then holds the cached count fixed while the input grows.
    #[test]
    fn a_small_prefix_warming_up_never_warns() {
        let recorded = [
            (947, 0),
            (1140, 0),
            (1239, 0),
            (1327, 0),
            (1388, 0),
            (1469, 0),
            (1665, 0),
            (1803, 0),
            (1936, 0),
            (2005, 0),
            (2100, 1792),
            (2154, 1792),
            (2222, 1792),
            (2326, 1792),
        ];
        assert_eq!(run(&recorded), 0);
    }

    #[test]
    fn a_large_prefix_that_stops_hitting_warns_once() {
        assert_eq!(run(&stalled(MAX_MISSES - 1)), 0);
        assert_eq!(run(&stalled(MAX_MISSES)), 1);
        assert_eq!(run(&stalled(MAX_MISSES * 2)), 2);
    }

    #[test]
    fn a_cached_count_still_growing_is_stale_not_a_miss() {
        let growing: Vec<(u64, u64)> = (1..=20).map(|i| (8000, 100 * i)).collect();
        assert_eq!(run(&growing), 0);
    }

    #[test]
    fn a_hit_clears_the_streak() {
        let mut streak = stalled(MAX_MISSES - 1);
        streak.push((8000, 7936));
        streak.extend(vec![(8000, 0); MAX_MISSES - 1]);
        assert_eq!(run(&streak), 0);
        streak.push((8000, 0));
        assert_eq!(run(&streak), 1);
    }

    #[test]
    fn an_unjudged_call_neither_counts_nor_resets() {
        let mut monitor = CacheMonitor::default();
        let mut t = Stamp::now();
        for _ in 0..WARMUP_CALLS as usize + MAX_MISSES - 1 {
            t = call(&mut monitor, t, usage(8000, 0), false).1;
        }
        // A broken request is not evidence, and neither is a small prompt.
        t = call(&mut monitor, t, usage(8000, 0), true).1;
        t = call(&mut monitor, t, usage(1500, 0), false).1;
        assert!(!monitor.tripped());
        call(&mut monitor, t, usage(8000, 0), false);
        assert!(monitor.tripped());
    }

    #[test]
    fn a_seeded_guard_checks_the_next_call_against_the_seed() {
        let mut guard = CacheGuard::new("c1", None, true);
        guard.seed(&body("i", tools(), &[message("a")]));
        let next = body("i", tools(), &[message("a"), message("b")]);
        assert_eq!(guard.check(&next).unwrap(), None);
        let mut guard = CacheGuard::new("c1", None, true);
        guard.seed(&body("i", tools(), &[message("a")]));
        assert!(guard.check(&body("j", tools(), &[message("a")])).is_err());
    }

    #[test]
    fn reset_allows_a_named_break() {
        let mut guard = CacheGuard::new("c1", None, true);
        guard.check(&body("i", tools(), &[message("a")])).unwrap();
        guard.reset("compaction");
        assert_eq!(guard.check(&body("j", tools(), &[])).unwrap(), None);
        assert!(guard.check(&body("k", tools(), &[])).is_err());
    }

    /// When `stagger` lets a second call on `key` go, measured from now.
    fn second(stagger: &std::sync::Arc<Stagger>, key: &str) -> tokio::task::JoinHandle<Duration> {
        let stagger = stagger.clone();
        let key = key.to_string();
        let start = tokio::time::Instant::now();
        tokio::spawn(async move {
            let _held = stagger.hold(&key).await;
            start.elapsed()
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_waits_for_the_first_on_its_key_to_start_answering() {
        let stagger = std::sync::Arc::new(Stagger::default());
        let mut first = stagger.hold("s-worker").await;
        let waiting = second(&stagger, "s-worker");
        let other = second(&stagger, "s-reviewer");
        assert_eq!(
            other.await.unwrap(),
            Duration::ZERO,
            "another key is not held"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        first.warm();
        assert_eq!(waiting.await.unwrap(), Duration::from_secs(2));
        let after = second(&stagger, "s-worker");
        assert_eq!(
            after.await.unwrap(),
            Duration::ZERO,
            "a warm key holds no one"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_hold_gives_up_at_the_cap() {
        let stagger = std::sync::Arc::new(Stagger::default());
        let _first = stagger.hold("s-worker").await;
        let waiting = second(&stagger, "s-worker");
        assert_eq!(waiting.await.unwrap(), STAGGER_CAP);
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_call_that_fails_lets_its_waiters_go() {
        let stagger = std::sync::Arc::new(Stagger::default());
        let first = stagger.hold("s-worker").await;
        let waiting = second(&stagger, "s-worker");
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(first);
        assert_eq!(waiting.await.unwrap(), Duration::from_secs(1));
        let alone = second(&stagger, "s-worker");
        assert_eq!(alone.await.unwrap(), Duration::ZERO, "nothing is in flight");
    }

    #[tokio::test(start_paused = true)]
    async fn a_warm_older_than_the_cache_holds_again() {
        let stagger = std::sync::Arc::new(Stagger::default());
        stagger.hold("s-worker").await.warm();
        tokio::time::advance(CACHE_TTL).await;
        let mut first = stagger.hold("s-worker").await;
        let waiting = second(&stagger, "s-worker");
        tokio::time::sleep(Duration::from_millis(300)).await;
        first.warm();
        assert_eq!(waiting.await.unwrap(), Duration::from_millis(300));
    }
}
