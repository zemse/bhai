//! Minimal streaming client for the Responses API behind a ChatGPT/Codex subscription.
//!
//! Endpoint, headers and request shape mirror openai/codex (`codex-rs/core/src/client.rs`
//! and `codex-rs/model-provider-info`): `POST https://chatgpt.com/backend-api/codex/responses`
//! with the ChatGPT access token as a bearer and the workspace id in `ChatGPT-Account-ID`.
//!
//! A model id prefixed `ollama:` is served by Ollama on this machine instead; the body
//! and the stream are then [`crate::ollama`]'s, and everything else here is the same.
//!
//! With `websocket = true` a conversation's calls go over [`crate::websocket`] instead,
//! and over HTTPS whenever a socket cannot be had.

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{Value, json};

use crate::auth::{self, Auth};
use crate::cache::{self, CacheBreak, CacheGuard};
use crate::compact;
use crate::limits::{self, RateLimits};
use crate::ollama;
use crate::websocket::{self, Last, Refusal, Socket};

/// The ChatGPT backend, which the Codex endpoints and the usage endpoint hang off.
const BACKEND: &str = "https://chatgpt.com/backend-api";
/// Stands in for [`BACKEND`] in a debug build; how `tests/` run the binary on a fake.
const TEST_BASE_URL: &str = "BHAI_TEST_BASE_URL";
pub(crate) const ORIGINATOR: &str = "codex_cli_rs";
const DEFAULT_MODEL: &str = "gpt-5.5";
const DEFAULT_EFFORT: &str = "medium";
/// Give up on a stream that has produced nothing for this long.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Give up on a stream whose last event was this long ago, however many keepalives it
/// has sent since, each of which rearms [`IDLE_TIMEOUT`].
const STALL_CEILING: Duration = Duration::from_secs(600);
/// How often a wait inside [`IDLE_TIMEOUT`] looks at the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(50);
const MAX_ATTEMPTS: usize = 3;
/// The wait before the first retry; each one after waits three times as long.
const BACKOFF: Duration = Duration::from_millis(500);
/// The longest `Retry-After` slept inside a turn. Asked for more, the call fails and
/// says so rather than holding the turn silent for minutes.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(30);
/// The longest a turn waits for the network to come back before it gives up, when
/// `BHAI_OFFLINE_WAIT_SECS` does not override it. Past this the turn fails cleanly rather
/// than holding a headless or `--serve` session open indefinitely.
const OFFLINE_HARD_CAP: Duration = Duration::from_secs(60 * 60);
/// The wait between reachability probes while offline: it grows from the first to the
/// second and is capped there, so a long outage is polled at a steady, cheap rate.
const OFFLINE_PROBE_MIN: Duration = Duration::from_secs(2);
const OFFLINE_PROBE_MAX: Duration = Duration::from_secs(15);
/// How long a reachability probe waits for the backend before it counts as still down.
const OFFLINE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The error code for a request longer than the model's context window.
const OVERFLOW_CODE: &str = "context_length_exceeded";
/// Error codes that fail the same way however often they are sent: the plan is out of
/// quota, or a policy refused it.
const TERMINAL_CODES: [&str; 6] = [
    "insufficient_quota",
    "usage_not_included",
    "usage_limit_reached",
    "cyber_policy",
    "bio_policy",
    "misalignment_policy_violation",
];
/// Error codes the backend uses for a load it expects to pass.
const TRANSIENT_CODES: [&str; 5] = [
    "server_is_overloaded",
    "slow_down",
    "rate_limit_exceeded",
    "server_error",
    "websocket_connection_limit_reached",
];
/// How long a finished call waits on a usage fetch still out, before leaving it.
const USAGE_WAIT: Duration = Duration::from_secs(2);
/// The backend's routing token: sent back, it brings a call to the backend that answered
/// the turn's first call, where that call's prefix is cached.
const TURN_STATE: &str = "x-codex-turn-state";
/// The `service_tier` `/fast` asks for, as openai/codex's fast mode sends it.
pub const FAST_TIER: &str = "priority";
/// The `text.verbosity` values the Responses API takes.
pub const VERBOSITIES: [&str; 3] = ["low", "medium", "high"];
/// The longest a WebSocket upgrade may take before the call goes over HTTPS.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// The `reasoning.effort` values the Responses API takes. The models catalog also lists
/// `ultra` for some models, which the API refuses.
pub const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// [`BACKEND`], or [`TEST_BASE_URL`] where a debug build has it set. A release build never
/// reads it, so the environment cannot send the subscription's token anywhere else.
pub(crate) fn backend() -> String {
    if cfg!(debug_assertions)
        && let Ok(url) = std::env::var(TEST_BASE_URL)
        && !url.trim().is_empty()
    {
        return url.trim().trim_end_matches('/').to_string();
    }
    BACKEND.to_string()
}

/// The Codex endpoints, under [`backend`].
pub(crate) fn base_url() -> String {
    format!("{}/codex", backend())
}

/// A request the backend refused as malformed: sent again, it fails the same way.
#[derive(Debug)]
pub struct BadRequest(pub String);

impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRequest {}

/// Whether `e` is the backend refusing the request itself.
pub fn bad_request(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| cause.is::<BadRequest>())
}

/// A request the backend refused as longer than the model's context window: sent again
/// it fails the same way, but a compacted history may fit.
#[derive(Debug)]
pub struct ContextOverflow(pub String);

impl std::fmt::Display for ContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ContextOverflow {}

/// Whether `e` is the backend refusing a request as too long for the context window.
pub fn context_overflow(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| cause.is::<ContextOverflow>())
}

/// What a failure of the Codex credentials says first: `auth.json` could not be read or
/// refreshed, or the backend refused what it holds.
pub const AUTH_FAILED: &str = "auth failed";

/// The context that marks a failure of the Codex credentials. Every call after it fails
/// the same way until the user signs in again.
#[derive(Debug)]
pub struct AuthFailed;

impl std::fmt::Display for AuthFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(AUTH_FAILED)
    }
}

/// Whether `e` is the Codex credentials failing.
pub fn auth_failed(e: &anyhow::Error) -> bool {
    e.downcast_ref::<AuthFailed>().is_some()
}

/// The network came back after the prompt cache's lifetime had already passed, so the
/// call was not re-sent on its own. The turn owner asks the user before resuming, since
/// the next call is a cold, full-price one.
#[derive(Debug)]
pub struct OfflineResume;

impl std::fmt::Display for OfflineResume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the network returned after the prompt cache expired")
    }
}

impl std::error::Error for OfflineResume {}

/// Whether `e` is a call held back for a resume confirmation after a long outage.
pub fn offline_resume(e: &anyhow::Error) -> bool {
    e.downcast_ref::<OfflineResume>().is_some()
}

/// Whether `model` takes an effort change as a `configuration_update` input item, which
/// leaves the request's own `reasoning.effort`, and so the cached prefix, as it was. The
/// GPT-6 family only: on any other model the effort is part of the rendered prefix.
pub fn takes_effort_updates(model: &str) -> bool {
    model == "gpt-6" || model.starts_with("gpt-6-") || model.starts_with("gpt-6.")
}

/// The item that puts a conversation on `effort` from the next response on.
pub fn effort_update(effort: &str) -> Value {
    json!({ "type": "configuration_update", "reasoning": { "effort": effort } })
}

/// Whether `model` compacts on the server: sent the history with a `compaction_trigger`
/// after it, the backend answers with one opaque `compaction` item that stands for it.
/// The GPT-6 family only, as with effort updates.
pub fn compacts_on_server(model: &str) -> bool {
    takes_effort_updates(model)
}

/// The item that asks the backend to compact the history in front of it.
pub fn compaction_trigger() -> Value {
    json!({ "type": "compaction_trigger" })
}

/// The effort the last `configuration_update` in `history` put the conversation on.
pub fn announced_effort(history: &[Value]) -> Option<&str> {
    history
        .iter()
        .rev()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("configuration_update"))
        .and_then(|item| item.pointer("/reasoning/effort"))
        .and_then(Value::as_str)
}

/// Where a session's inference runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// The Responses API behind the ChatGPT/Codex subscription.
    Codex,
    /// A model served by Ollama on this machine.
    Ollama,
}

impl Provider {
    /// The backend a model id names: `ollama:<name>` is local, anything else is Codex.
    pub fn of(model: &str) -> Self {
        match model.starts_with(ollama::PREFIX) {
            true => Provider::Ollama,
            false => Provider::Codex,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Provider::Codex => "codex",
            Provider::Ollama => "ollama",
        }
    }

    /// Whether a call that lost the network may be re-sent silently once it comes back,
    /// given how long since this conversation last reached the backend (`None` if it
    /// never has). Codex resumes on its own only while the prompt cache that a resend
    /// would reuse is still likely to be there; past that the resend is a cold call, so
    /// the turn owner asks first. A backend with no prompt cache (Ollama) has nothing to
    /// lose, so it always resumes silently within the hard cap.
    fn resume_silently(self, since_last: Option<Duration>) -> bool {
        match self {
            Provider::Codex => since_last.is_some_and(|d| d < cache::CACHE_TTL),
            Provider::Ollama => true,
        }
    }
}

/// What the config asks for, under the environment and above the Codex CLI's own file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Choice {
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Where the Ollama server is, when the model is one of its own.
    pub ollama_url: Option<String>,
    /// `reasoning.context` for Codex requests, such as `all_turns`; left out when unset.
    pub reasoning_context: Option<String>,
    /// `text.verbosity` for Codex requests; left out when unset.
    pub verbosity: Option<String>,
    /// `websocket`: a conversation's Codex calls go over the Responses WebSocket.
    pub websocket: bool,
    /// `stagger`: a Codex call waits for another on its cache key to start answering.
    /// Off by default: measured, the backend already served a concurrent second child
    /// the prefix the first was writing, so the hold only added latency.
    pub stagger: bool,
}

pub use crate::speed::{Input, Output};

/// What the UI is told while a turn streams.
#[derive(Debug, Clone)]
pub enum Delta {
    /// Output timing on the backend's clock, independent of display delivery.
    Output(Output),
    /// Prompt evaluation measured by the backend, where available.
    Input(Input),
    Reasoning(String),
    Text(String),
    /// Text of a message in the `commentary` phase: a preamble the model writes before
    /// it carries on, not its answer.
    Commentary(String),
    /// How the call's stream paced itself, sent when it completes and just before its
    /// [`Delta::Usage`], which a call that reported no usage does not send.
    Stalls(Stalls),
    Usage(Usage),
    /// The request about to be sent breaks the prompt cache, or `None` when it is clean.
    Cache(Option<CacheBreak>),
    /// Rate-limit headroom from the response headers or a stream event.
    RateLimits(RateLimits),
    /// The backend stopped the model at its output cap: what streamed is the whole
    /// answer, and there is no more of it to ask for.
    Truncated,
    /// The backend said the turn is not over (`end_turn: false`), so an answer with no
    /// tool call is not the last word and the model is sampled again.
    Continues,
    /// A call that asked for [`FAST_TIER`] says it was served at this tier instead, so
    /// the client has turned `/fast` off. Sent once, by the call that turned it off.
    Downgraded(String),
    /// The call failed with `reason` and is sent again, as attempt `attempt` of `of`,
    /// once `delay` is up.
    Retrying {
        attempt: usize,
        of: usize,
        delay: Duration,
        reason: String,
    },
    /// Something about the transport the user should hear once.
    Notice(String),
    /// A call lost the network (`true`) or reached it again (`false`), for the status
    /// indicator while the turn waits.
    Offline(bool),
}

/// Token counts for one model call, as `response.completed` reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct Usage {
    pub input: u64,
    /// Input tokens served from the prompt cache.
    pub cached: u64,
    /// Input tokens written to the prompt cache, where the backend reports them.
    pub cache_write: u64,
    pub output: u64,
    /// Output tokens spent on reasoning.
    pub reasoning: u64,
}

impl Usage {
    /// Take `freed` tokens off the input, as compaction does to the next call's.
    pub fn shrink(&mut self, freed: u64) {
        self.input = self.input.saturating_sub(freed);
        self.cached = self.cached.min(self.input);
    }

    /// Read the counts from a `response.completed` event. A missing field counts as zero,
    /// but a missing usage block is `None`: that call's cost is unknown, not free.
    pub fn from_completed(event: &Value) -> Option<Self> {
        let usage = event.pointer("/response/usage").filter(|u| u.is_object())?;
        let count = |path: &str| {
            usage
                .pointer(&format!("/{path}"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        Some(Self {
            input: count("input_tokens"),
            cached: count("input_tokens_details/cached_tokens"),
            cache_write: count("input_tokens_details/cache_write_tokens"),
            output: count("output_tokens"),
            reasoning: count("output_tokens_details/reasoning_tokens"),
        })
    }

    /// Percent of the input that was a cache hit, when there was any input.
    pub fn cache_rate(&self) -> Option<f64> {
        (self.input > 0).then(|| self.cached as f64 * 100.0 / self.input as f64)
    }
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        self.input += other.input;
        self.cached += other.cached;
        self.cache_write += other.cache_write;
        self.output += other.output;
        self.reasoning += other.reasoning;
    }
}

/// The silences between one parsed stream event and the next in a model call. Only
/// events count, so a keepalive that rearms [`IDLE_TIMEOUT`] still shows as a stall.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Stalls {
    /// From the response headers to the first event: the wait before the model starts.
    pub first_ms: u64,
    /// The longest gap after the first event.
    pub longest_ms: u64,
    pub over_50ms: u32,
    pub over_100ms: u32,
    pub over_250ms: u32,
}

/// Times the events of one attempt into [`Stalls`].
pub(crate) struct Gaps {
    last: std::time::Instant,
    started: bool,
    stalls: Stalls,
}

impl Gaps {
    pub(crate) fn new(at: std::time::Instant) -> Self {
        Self {
            last: at,
            started: false,
            stalls: Stalls::default(),
        }
    }

    pub(crate) fn event(&mut self, at: std::time::Instant) {
        let gap = at.saturating_duration_since(self.last).as_millis() as u64;
        self.last = at;
        let s = &mut self.stalls;
        if !std::mem::replace(&mut self.started, true) {
            s.first_ms = gap;
            return;
        }
        s.longest_ms = s.longest_ms.max(gap);
        s.over_50ms += u32::from(gap >= 50);
        s.over_100ms += u32::from(gap >= 100);
        s.over_250ms += u32::from(gap >= 250);
    }

    pub(crate) fn stalls(&self) -> Stalls {
        self.stalls
    }
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    session_id: String,
    /// The `session-id` header, which the backend finds a cached prefix by: the session
    /// id, or for a session `/fork` copied, the one it was copied from.
    wire_session: String,
    /// The prompt cache key; the session id unless this is a child's client.
    cache_key: String,
    model: String,
    /// The request's `reasoning.effort`, which stays put on a model that takes updates.
    effort: String,
    /// The effort a `configuration_update` puts the conversation on, where it differs.
    in_force: Option<String>,
    /// Where the Ollama server is, for a model served by one.
    ollama_url: String,
    /// The configured context window, when one is set; what Ollama is asked to hold.
    window: Option<u64>,
    /// The conversation's cache guard; shared by clones, fresh for each child.
    guard: Arc<Mutex<CacheGuard>>,
    /// When a call last reached the backend, which is when the prompt cache was last
    /// written. Read when a call loses the network, to decide whether a resend still
    /// finds a warm cache. Shared by clones, fresh for each child.
    last_sent: Arc<Mutex<Option<std::time::Instant>>>,
    /// A child's client: it resumes an offline call once the network is back without
    /// asking, cache or not, since the parent already consented to the whole task.
    is_child: bool,
    /// `--profile`: where the rate-limit response headers are logged.
    header_log: Option<PathBuf>,
    /// The turn's first [`TURN_STATE`]; shared by clones, fresh for each child.
    turn_state: Arc<Mutex<Option<String>>>,
    /// A fork's parent's [`TURN_STATE`] when it forked, which each of the fork's turns
    /// starts from: the backend it routes to holds the prefix the fork reads.
    fork_route: Option<String>,
    /// `/fast`: conversation calls ask for [`FAST_TIER`]. Shared by clones and children,
    /// so a switch reaches the calls left in a running turn.
    fast: Arc<AtomicBool>,
    /// `reasoning.context` and `text.verbosity`, set from the config.
    controls: Controls,
    /// The WebSocket transport, where the config turns it on.
    ws: Option<Ws>,
    /// A fork's `tool_choice`, in place of `auto`: the parent's tools, of which it may call
    /// only some.
    tool_choice: Option<Value>,
    /// Calls in flight per cache key, where `stagger` is on; shared by clones, children
    /// and forks, since those are what share a key.
    stagger: Option<Arc<cache::Stagger>>,
    /// The cap on a call's output tokens, reasoning included; set only for the summary call.
    max_output: Option<u64>,
}

/// Request fields the config may add to Codex calls. Unset, a request is what it was
/// before they existed, so the cached prefix keeps its shape.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Controls {
    pub reasoning_context: Option<String>,
    pub verbosity: Option<String>,
}

#[derive(Clone)]
struct Ws {
    /// HTTP/1.1 only: an upgrade cannot ride an HTTP/2 connection.
    http: reqwest::Client,
    /// The conversation's socket, held for a whole call; shared by clones, fresh for
    /// each child.
    socket: Arc<tokio::sync::Mutex<Socket>>,
    /// Set once the backend refuses an upgrade, for every conversation of the session.
    refused: Arc<AtomicBool>,
}

impl Client {
    pub fn new(choice: &Choice) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .build()
            .context("could not build HTTP client")?;
        let (model, effort) = model_settings(choice);
        let session_id = uuid::Uuid::new_v4().to_string();
        let ws = match choice.websocket {
            true => Some(Ws {
                http: reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(20))
                    .http1_only()
                    .build()
                    .context("could not build HTTP client")?,
                socket: Arc::default(),
                refused: Arc::default(),
            }),
            false => None,
        };
        Ok(Self {
            http,
            cache_key: session_id.clone(),
            wire_session: session_id.clone(),
            guard: guard(&session_id, &session_id, false),
            last_sent: Arc::default(),
            is_child: false,
            session_id,
            model,
            effort,
            in_force: None,
            ollama_url: choice
                .ollama_url
                .clone()
                .or_else(|| env("BHAI_OLLAMA_URL"))
                .unwrap_or_else(|| ollama::DEFAULT_URL.to_string()),
            window: None,
            header_log: None,
            turn_state: Arc::default(),
            fork_route: None,
            fast: Arc::default(),
            controls: Controls {
                reasoning_context: choice.reasoning_context.clone(),
                verbosity: choice.verbosity.clone(),
            },
            ws,
            tool_choice: None,
            stagger: choice.stagger.then(Arc::default),
            max_output: None,
        })
    }

    /// The configured context window, which Ollama is asked for rather than left to
    /// guess. Compaction reads the same number, so the two agree on what fits.
    pub fn with_window(mut self, window: Option<u64>) -> Self {
        self.window = window;
        self
    }

    /// Which backend this client's model is served by.
    pub fn provider(&self) -> Provider {
        Provider::of(&self.model)
    }

    /// Fail before the terminal is taken over when the backend cannot serve the model:
    /// no ChatGPT credentials, or an Ollama server that is not running it.
    pub async fn preflight(&self) -> Result<()> {
        match self.provider() {
            Provider::Codex => auth::load(&self.http).await.map(|_| ()),
            Provider::Ollama => ollama::preflight(&self.http, &self.ollama_url, &self.model).await,
        }
    }

    /// `--strict-cache`: refuse to send a request that breaks the prompt cache.
    pub fn strict_cache(mut self, strict: bool) -> Self {
        self.guard = guard(&self.session_id, &self.session_id, strict);
        self
    }

    /// Whether `--strict-cache` is on for this client.
    pub fn strict(&self) -> bool {
        self.guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .strict()
    }

    /// Append the rate-limit response headers of every call to `path`.
    pub fn log_headers(mut self, path: Option<PathBuf>) -> Self {
        self.header_log = path;
        self
    }

    /// An identity's model and effort, where set, in place of the configured ones.
    pub fn with_overrides(mut self, model: Option<String>, effort: Option<String>) -> Self {
        self.model = model.unwrap_or(self.model);
        self.effort = effort.unwrap_or(self.effort);
        self.in_force = None;
        self
    }

    /// Run at `effort` by `configuration_update`, keeping the request's own effort.
    pub fn with_effort_in_force(mut self, effort: Option<String>) -> Self {
        self.in_force = effort.filter(|effort| *effort != self.effort);
        self
    }

    /// The same session on another model, for `/model`. The guard is shared with the
    /// client this came from, and a different model reads a different cached prefix, so
    /// the switch forgets the last request rather than reporting it as a break. An
    /// effort alone changes only the `reasoning` field, so it is forgotten the same way,
    /// unless the model takes the change as an update, which leaves the request alone.
    pub fn switch(&self, model: &str, effort: &str) -> Self {
        if model == self.model && takes_effort_updates(model) {
            return self.clone().with_effort_in_force(Some(effort.to_string()));
        }
        let reason = match model == self.model {
            true => "the effort changed",
            false => "the model changed",
        };
        let switched = self
            .clone()
            .with_overrides(Some(model.to_string()), Some(effort.to_string()));
        switched.reset_cache(reason);
        switched
    }

    /// Send later calls at [`FAST_TIER`], or at the plan's default tier; returns whether
    /// fast is now on. Only the Codex backend has tiers, so on Ollama it stays off.
    pub fn set_fast(&self, on: bool) -> bool {
        let on = on && self.provider() == Provider::Codex;
        self.fast.store(on, Ordering::Relaxed);
        on
    }

    /// Whether conversation calls ask for [`FAST_TIER`].
    pub fn fast(&self) -> bool {
        self.fast.load(Ordering::Relaxed)
    }

    /// The tier a call that asked for [`FAST_TIER`] was `served` at instead, having
    /// turned fast off. A reply that names no tier proves nothing, so fast stays on; of
    /// several calls in flight, only the first to turn it off reports it.
    fn downgraded(&self, body: &Value, served: Option<String>) -> Option<String> {
        let served = served.filter(|tier| tier != FAST_TIER)?;
        (body.get("service_tier").and_then(Value::as_str) == Some(FAST_TIER)
            && self
                .fast
                .compare_exchange(true, false, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok())
        .then_some(served)
    }

    /// Where this client's Ollama server is, for asking it what it has pulled.
    pub fn ollama_url(&self) -> &str {
        &self.ollama_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn effort(&self) -> &str {
        &self.effort
    }

    /// The effort the model runs at: an update's, else the request's.
    pub fn effort_in_force(&self) -> &str {
        self.in_force.as_deref().unwrap_or(&self.effort)
    }

    /// Continue session `id`, so the prompt cache key stays the same. Call before
    /// `strict_cache`, which keeps this id.
    pub fn with_session(mut self, id: &str) -> Self {
        self.session_id = id.to_string();
        self.cache_key = self.session_id.clone();
        self.wire_session = self.session_id.clone();
        self.guard = guard(&self.session_id, &self.session_id, false);
        self
    }

    /// Send under this prompt cache key and `session-id` rather than the session id, for
    /// a session `/fork` copied from another. Call after `with_session`, which sets both.
    pub fn with_cache_key(mut self, key: Option<&str>) -> Self {
        if let Some(key) = key {
            self.cache_key = key.to_string();
            self.wire_session = key.to_string();
        }
        self
    }

    /// Take `input` as already sent with these instructions and tools.
    pub fn seed(&self, instructions: &str, tools: &[Value], input: &[Value]) {
        if self.provider() != Provider::Codex {
            return; // no other backend has a prompt cache to keep
        }
        let body = self.body(instructions, tools, input);
        self.guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .seed(&body);
    }

    /// Forget the last request, for an intended break such as a compaction.
    pub fn reset_cache(&self, reason: &str) {
        self.guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset(reason);
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The conversation's own id: the session's, or a child's cache key.
    pub fn conversation(&self) -> &str {
        &self.cache_key
    }

    /// The client for a child running as `identity`: its overrides, and a cache key of
    /// its own so children of one identity share a cached prefix.
    pub fn for_child(&self, identity: &crate::identity::Identity) -> Self {
        // A child's conversation is its own, so it asks for the parent's effort outright.
        let effort = self.effort_in_force().to_string();
        let mut child = self
            .clone()
            .with_overrides(None, Some(effort))
            .with_overrides(identity.model.clone(), identity.effort.clone());
        // One identity can now run on more than one model, so the key has to separate
        // them: two children sharing a key would each cold-start the other's prefix.
        child.cache_key = match child.model() == self.model() {
            true => format!("{}-{}", self.session_id, identity.name),
            false => format!("{}-{}-{}", self.session_id, identity.name, child.model()),
        };
        let strict = self
            .guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .strict();
        let id = uuid::Uuid::new_v4().simple().to_string();
        child.guard = guard(
            &format!("{}/{}", child.cache_key, &id[..6]),
            &self.session_id,
            strict,
        );
        child.turn_state = Arc::default();
        child.fork_route = None;
        child.last_sent = Arc::default();
        child.is_child = true;
        if let Some(ws) = &mut child.ws {
            ws.socket = Arc::default();
        }
        child
    }

    /// The client for a fork of this conversation: the same model, effort, cache key and
    /// session id, so its first request reads the prefix this one cached, with
    /// `tool_choice` narrowing the tools it may call, routed to the backend this turn's
    /// calls went to. Everything else a conversation keeps between calls is its own, as a
    /// child's is.
    pub fn for_fork(&self, tool_choice: Value) -> Self {
        let mut fork = self.clone();
        let strict = self
            .guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .strict();
        let id = uuid::Uuid::new_v4().simple().to_string();
        fork.guard = guard(
            &format!("{}/fork-{}", self.cache_key, &id[..6]),
            &self.session_id,
            strict,
        );
        fork.fork_route = self.turn_state();
        fork.turn_state = Arc::new(Mutex::new(fork.fork_route.clone()));
        fork.last_sent = Arc::default();
        fork.is_child = true;
        if let Some(ws) = &mut fork.ws {
            ws.socket = Arc::default();
        }
        fork.tool_choice = Some(tool_choice);
        fork
    }

    /// The same conversation with each call's output capped at `tokens`. The cap is not
    /// a field the cache guard holds fixed, so a capped call still reads the cached prefix.
    pub fn capped(&self, tokens: u64) -> Self {
        let mut capped = self.clone();
        capped.max_output = Some(tokens);
        capped
    }

    /// Start a turn: its calls are routed afresh rather than after the last turn's.
    pub fn begin_turn(&self) {
        *self.turn_state.lock().unwrap_or_else(|e| e.into_inner()) = self.fork_route.clone();
    }

    /// The routing token this turn's calls carry, once a call has been given one.
    fn turn_state(&self) -> Option<String> {
        self.turn_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Keep `found` unless the turn already has a token: the first one is replayed.
    fn observe_turn_state(&self, found: Option<&str>) {
        let mut held = self.turn_state.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            *held = found.filter(|s| !s.is_empty()).map(str::to_string);
        }
    }

    /// Run one model call and return the assistant's output items verbatim,
    /// so they can be replayed into the next request unmodified.
    pub async fn respond(
        &self,
        instructions: &str,
        tools: &[Value],
        input: &[Value],
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<Value>> {
        let body = self.body(instructions, tools, input);
        // Only the Codex backend has a prompt cache, and the guard reads a Responses
        // body, so an Ollama call is neither checked nor reported.
        if self.provider() == Provider::Codex {
            // Checked once per call, so retries of the same body are not compared.
            let checked = self
                .guard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .check(&body);
            let found = match checked {
                Ok(found) => found,
                // Strict mode refuses the call, but the break still belongs in the status bar.
                Err(e) => {
                    if let Some(found) = cache::refused(&e) {
                        on_delta(Delta::Cache(Some(found.clone())));
                    }
                    return Err(e);
                }
            };
            on_delta(Delta::Cache(found));
        }
        let mut held = match &self.stagger {
            Some(stagger) if self.provider() == Provider::Codex => {
                match unless_cancelled(stagger.hold(&self.cache_key), cancel).await {
                    Some(held) => Some(held),
                    None => bail!("interrupted"),
                }
            }
            _ => None,
        };
        let on_delta = &mut |delta: Delta| {
            if let Some(held) = &mut held
                && warms(&delta)
            {
                held.warm();
            }
            on_delta(delta)
        };

        let mut backoff = BACKOFF;
        let mut attempt = 1;
        loop {
            let sent = self.attempt(self.provider(), &body, true, on_delta, cancel);
            let (e, asked) = match sent.await {
                Ok(items) => {
                    *self.last_sent.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(std::time::Instant::now());
                    return Ok(items);
                }
                Err(Error::Interrupted) => bail!("interrupted"),
                Err(Error::Fatal(e)) => return Err(e),
                // Not a retry: the call never left the machine, so it does not count
                // against the attempt cap. Wait for the network, then re-send from the
                // top, or hand the resume decision back when the cache has gone stale.
                Err(Error::Offline(e)) => match self.wait_for_network(on_delta, cancel).await {
                    Offline::Interrupted => bail!("interrupted"),
                    Offline::GaveUp(waited) => {
                        return Err(anyhow!(
                            "{e} (offline for {}m; giving up, run again to resume)",
                            waited.as_secs() / 60
                        ));
                    }
                    Offline::Back => {
                        let since_last = self
                            .last_sent
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|at| at.elapsed());
                        if self.is_child || self.provider().resume_silently(since_last) {
                            on_delta(Delta::Notice("network back; resuming".to_string()));
                            continue;
                        }
                        return Err(OfflineResume.into());
                    }
                },
                Err(Error::Retryable(e)) => (e, None),
                Err(Error::RetryAfter(e, after)) => (e, Some(after)),
            };
            if attempt == MAX_ATTEMPTS {
                return Err(e);
            }
            let delay = match asked {
                Some(after) if after > RETRY_AFTER_CAP => {
                    return Err(anyhow!(
                        "{e} (the backend asked to wait {}s before another try)",
                        after.as_secs()
                    ));
                }
                Some(after) => after,
                None => jitter(backoff, random_unit()),
            };
            attempt += 1;
            on_delta(Delta::Retrying {
                attempt,
                of: MAX_ATTEMPTS,
                delay,
                reason: format!("{e:#}"),
            });
            // An interrupt during the backoff means stop now, not once the sleep is over.
            if unless_cancelled(tokio::time::sleep(delay), cancel)
                .await
                .is_none()
            {
                bail!("interrupted");
            }
            backoff *= 3;
        }
    }

    /// One call outside the conversation: no tools, its own `prompt_cache_key` suffix,
    /// and no cache guard, so it never disturbs the conversation's cached prefix. One
    /// attempt only, so a caller's timeout means what it says. Returns the assistant's
    /// text and what the call cost.
    pub async fn aside(
        &self,
        key: &str,
        model: &str,
        effort: &str,
        instructions: &str,
        text: &str,
    ) -> Result<(String, Usage)> {
        let input = [json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": text }],
        })];
        let provider = Provider::of(model);
        let body = match provider {
            Provider::Codex => with_controls(
                request_body(
                    model,
                    effort,
                    &format!("{}-{key}", self.session_id),
                    instructions,
                    &[],
                    &input,
                ),
                &self.controls,
            ),
            Provider::Ollama => {
                ollama::request_body(model, instructions, &[], &input, self.window(model))
            }
        };
        let mut usage = Usage::default();
        let mut on_delta = |delta: Delta| {
            if let Delta::Usage(found) = delta {
                usage = found;
            }
        };
        let items = match self
            .attempt(
                provider,
                &body,
                false,
                &mut on_delta,
                &Arc::new(AtomicBool::new(false)),
            )
            .await
        {
            Ok(items) => items,
            Err(Error::Interrupted) => bail!("interrupted"),
            Err(
                Error::Retryable(e) | Error::RetryAfter(e, _) | Error::Offline(e) | Error::Fatal(e),
            ) => return Err(e),
        };
        Ok((output_text(&items), usage))
    }

    /// Wait for the backend to come back after a call could not reach it, probing it on a
    /// steady cadence and reporting the wait so the UI can show it. Gives up after the
    /// hard cap, and ends at once on an interrupt. The call this follows left no mark in
    /// the history, so once the network is back it is re-sent whole.
    async fn wait_for_network(
        &self,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> Offline {
        on_delta(Delta::Offline(true));
        on_delta(Delta::Notice(
            "connection lost; waiting for the network to come back".to_string(),
        ));
        let outcome = self.probe_until_back(on_delta, cancel).await;
        // However the wait ended, the indicator is cleared so the turn does not stay
        // marked offline once it moves on.
        on_delta(Delta::Offline(false));
        outcome
    }

    /// Probe the backend until it answers, the hard cap passes, or an interrupt lands.
    async fn probe_until_back(
        &self,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> Offline {
        let cap = offline_hard_cap();
        let started = std::time::Instant::now();
        let mut backoff = OFFLINE_PROBE_MIN;
        let mut announced = started;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Offline::Interrupted;
            }
            if started.elapsed() >= cap {
                return Offline::GaveUp(started.elapsed());
            }
            if self.reachable(cancel).await {
                return Offline::Back;
            }
            // A line once a minute, not on every probe, so a long outage does not flood
            // the transcript.
            if announced.elapsed() >= Duration::from_secs(60) {
                on_delta(Delta::Notice(format!(
                    "still offline after {}m; waiting",
                    started.elapsed().as_secs() / 60
                )));
                announced = std::time::Instant::now();
            }
            if unless_cancelled(tokio::time::sleep(backoff), cancel)
                .await
                .is_none()
            {
                return Offline::Interrupted;
            }
            backoff = (backoff * 2).min(OFFLINE_PROBE_MAX);
        }
    }

    /// Whether the backend answers at all, for deciding the network is back. Any reply,
    /// even an error status, proves the route is open; only a transport failure means it
    /// is still down. The probe is its own short-lived request, so a hung connect cannot
    /// hold the wait past its timeout.
    async fn reachable(&self, cancel: &Arc<AtomicBool>) -> bool {
        let url = match self.provider() {
            Provider::Codex => backend(),
            Provider::Ollama => self.ollama_url.clone(),
        };
        let probe = self.http.get(url).timeout(OFFLINE_PROBE_TIMEOUT).send();
        match unless_cancelled(probe, cancel).await {
            None => false,
            Some(Ok(_)) => true,
            Some(Err(e)) => !offline(&e),
        }
    }

    /// The request body for one call, in whichever shape this client's backend reads.
    fn body(&self, instructions: &str, tools: &[Value], input: &[Value]) -> Value {
        match self.provider() {
            Provider::Codex => with_output_cap(
                with_tool_choice(
                    with_tier(
                        with_controls(
                            request_body(
                                &self.model,
                                &self.effort,
                                &self.cache_key,
                                instructions,
                                tools,
                                input,
                            ),
                            &self.controls,
                        ),
                        self.fast(),
                    ),
                    self.tool_choice.as_ref(),
                ),
                self.max_output,
            ),
            Provider::Ollama => ollama::with_output_cap(
                ollama::request_body(
                    &self.model,
                    instructions,
                    tools,
                    input,
                    self.window(&self.model),
                ),
                self.max_output,
            ),
        }
    }

    /// The window to ask a backend for: the configured one, else what `model` is
    /// assumed to hold, which is what compaction measures against too.
    fn window(&self, model: &str) -> u64 {
        self.window
            .unwrap_or_else(|| compact::default_window(model))
    }

    /// One call. `provider` is passed rather than read off the client, since `aside`
    /// may run its model on the other backend. A `routed` call carries the turn's
    /// routing token and keeps the one it is given; an aside is outside the turn, and
    /// never goes over the conversation's socket.
    async fn attempt(
        &self,
        provider: Provider,
        body: &Value,
        routed: bool,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> std::result::Result<Vec<Value>, Error> {
        on_delta(Delta::Output(Output::Waiting));
        let result = self
            .attempt_inner(provider, body, routed, on_delta, cancel)
            .await;
        if result.is_err() {
            on_delta(Delta::Output(Output::Stopped));
        }
        result
    }

    async fn attempt_inner(
        &self,
        provider: Provider,
        body: &Value,
        routed: bool,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> std::result::Result<Vec<Value>, Error> {
        if provider == Provider::Ollama {
            return ollama::attempt(&self.http, &self.ollama_url, body, on_delta, cancel).await;
        }
        // A token near expiry is refreshed over the network, which is another wait an
        // interrupt has to be able to end.
        let mut auth = unless_cancelled(auth::load(&self.http), cancel)
            .await
            .ok_or(Error::Interrupted)?
            .map_err(|e| Error::Fatal(e.context(AuthFailed)))?;

        if routed
            && let Some(ws) = &self.ws
            && !ws.refused.load(Ordering::Relaxed)
            && let Some(done) = self.attempt_ws(ws, &mut auth, body, on_delta, cancel).await
        {
            return done;
        }

        let turn_state = routed.then(|| self.turn_state()).flatten();
        let turn_state = turn_state.as_deref();
        let mut resp = self.send(&auth, body, turn_state, cancel).await?;
        // A token revoked early or rotated by another process is not near expiry, so
        // `load` sent it. Once per call: a second 401 is a real refusal.
        if resp.status().as_u16() == 401 {
            auth = unless_cancelled(auth::recover(&self.http, &auth), cancel)
                .await
                .ok_or(Error::Interrupted)?
                .map_err(|e| Error::Fatal(e.context(AuthFailed)))?;
            resp = self.send(&auth, body, turn_state, cancel).await?;
        }

        self.read_headers(resp.headers(), on_delta);

        let status = resp.status();
        if !status.is_success() {
            let after = retry_after(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let error = parsed.get("error").unwrap_or(&Value::Null);
            let msg = api_error_message(&body).unwrap_or(body);
            let failed = anyhow!("{status}: {msg}");
            return Err(match classify(Some(status.as_u16()), error) {
                Class::Unauthorized => Error::Fatal(
                    anyhow!("unauthorized ({status}): {msg}. Run `codex login`.")
                        .context(AuthFailed),
                ),
                Class::Retry => match after {
                    Some(after) => Error::RetryAfter(failed, after),
                    None => Error::Retryable(failed),
                },
                Class::BadRequest => Error::Fatal(BadRequest(format!("{status}: {msg}")).into()),
                Class::Overflow => Error::Fatal(ContextOverflow(format!("{status}: {msg}")).into()),
                Class::Fatal => Error::Fatal(failed),
            });
        }
        if routed {
            let found = resp.headers().get(TURN_STATE).and_then(|v| v.to_str().ok());
            self.observe_turn_state(found);
        }

        let usage_fetch = self.usage_fetch(&auth);
        let mut call = Call::new(body["model"].as_str().unwrap_or(self.model()));
        self.read_sse(resp.bytes_stream(), &mut call, routed, on_delta, cancel)
            .await?;
        call.finish(self, body, usage_fetch, on_delta).await
    }

    /// Read the events of one response off an SSE `stream` into `call`, until it
    /// completes or the stream ends.
    async fn read_sse<B: AsRef<[u8]>, E: std::fmt::Display>(
        &self,
        stream: impl futures_util::Stream<Item = std::result::Result<B, E>>,
        call: &mut Call,
        routed: bool,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> std::result::Result<(), Error> {
        tokio::pin!(stream);
        let mut buf: Vec<u8> = Vec::new();
        let mut ceiling = tokio::time::Instant::now() + STALL_CEILING;
        loop {
            let next = watched_until(stream.next(), cancel, "stream idle for too long", ceiling);
            let chunk = match next.await? {
                None => return Ok(()),
                Some(Err(e)) => return Err(Error::Retryable(anyhow!("stream error: {e}"))),
                Some(Ok(chunk)) => chunk,
            };
            let received = std::time::Instant::now();
            buf.extend_from_slice(chunk.as_ref());

            while let Some(line) = take_line(&mut buf) {
                let line = line.trim_end_matches('\r');
                let Some(data) = line.strip_prefix("data:") else {
                    continue; // `event:` lines, comments and blank separators carry nothing
                };
                let Some(event) = parse_event(data) else {
                    continue;
                };
                ceiling = tokio::time::Instant::now() + STALL_CEILING;
                self.take(call, &event, received, routed, on_delta)?;
            }
            // The rest of the batch is drained above, so nothing sharing the terminal
            // event's chunk is lost by leaving here rather than waiting for the close.
            if call.completed {
                return Ok(());
            }
        }
    }

    /// The call over the conversation's socket, or `None` when it has to go over HTTPS
    /// instead. A socket that was closed while idle is opened again and the history
    /// replayed whole, once per call; one that fails mid-response is left for the retry.
    async fn attempt_ws(
        &self,
        ws: &Ws,
        auth: &mut Auth,
        body: &Value,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> Option<std::result::Result<Vec<Value>, Error>> {
        let mut socket = match unless_cancelled(ws.socket.lock(), cancel).await {
            Some(socket) => socket,
            None => return Some(Err(Error::Interrupted)),
        };
        let mut reopened = false;
        let mut replayed = false;
        loop {
            if socket.conn.is_none() {
                match self.connect(ws, auth, on_delta, cancel).await {
                    Ok(conn) => socket.conn = Some(conn),
                    Err(Refusal::Interrupted) => return Some(Err(Error::Interrupted)),
                    Err(Refusal::Failed(why)) => {
                        debug_log(
                            &json!({ "type": "bhai.websocket_failed", "why": why }).to_string(),
                        );
                        return None;
                    }
                    Err(Refusal::Refused(why)) => {
                        ws.refused.store(true, Ordering::Relaxed);
                        on_delta(Delta::Notice(format!(
                            "the backend refused the WebSocket ({why}); calls go over HTTPS"
                        )));
                        return None;
                    }
                }
            }
            let conn = socket.conn.as_mut()?;
            let last = conn.last.take();
            let (frame, delta) = websocket::frame(last.as_ref(), body);
            match self
                .stream_ws(conn, frame, body, auth, on_delta, cancel)
                .await
            {
                Streamed::Done(items, id) => {
                    conn.last = id.and_then(|id| Last::after(id, body, &items));
                    return Some(Ok(items));
                }
                // The socket lost the response the delta built on; the socket is fine.
                Streamed::Stale if delta && !replayed => replayed = true,
                Streamed::Closed if !reopened => {
                    socket.conn = None;
                    reopened = true;
                }
                Streamed::Stale | Streamed::Closed => {
                    socket.conn = None;
                    return Some(Err(Error::Retryable(anyhow!(
                        "the WebSocket closed before the response started"
                    ))));
                }
                // Whatever is still in flight on it would be read as the next response.
                Streamed::Failed(e) => {
                    socket.conn = None;
                    return Some(Err(e));
                }
            }
        }
    }

    /// Open a socket: the upgrade carries what an HTTPS call's headers would.
    async fn connect(
        &self,
        ws: &Ws,
        auth: &mut Auth,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> std::result::Result<websocket::Conn, Refusal> {
        let turn_state = self.turn_state();
        let (key, accept) = websocket::key();
        let upgrade = |auth: &Auth| {
            let req = ws
                .http
                .get(format!("{}/responses", base_url()))
                .header("Connection", "Upgrade")
                .header("Upgrade", "websocket")
                .header("Sec-WebSocket-Version", "13")
                .header("Sec-WebSocket-Key", &key)
                .header("OpenAI-Beta", websocket::BETA);
            let req = self.with_headers(req, auth, turn_state.as_deref());
            let sent = tokio::time::timeout(HANDSHAKE_TIMEOUT, req.send());
            async move {
                match unless_cancelled(sent, cancel).await {
                    None => Err(Refusal::Interrupted),
                    Some(Err(_)) => Err(Refusal::Failed("the upgrade timed out".to_string())),
                    Some(Ok(Err(e))) => Err(Refusal::Failed(format!("upgrade failed: {e}"))),
                    Some(Ok(Ok(resp))) => Ok(resp),
                }
            }
        };
        let mut resp = upgrade(auth).await?;
        if resp.status().as_u16() == 401 {
            *auth = match unless_cancelled(auth::recover(&self.http, auth), cancel).await {
                None => return Err(Refusal::Interrupted),
                Some(Err(e)) => return Err(Refusal::Failed(format!("{e:#}"))),
                Some(Ok(auth)) => auth,
            };
            resp = upgrade(auth).await?;
        }
        self.read_headers(resp.headers(), on_delta);
        let found = resp.headers().get(TURN_STATE).and_then(|v| v.to_str().ok());
        self.observe_turn_state(found);
        websocket::open(resp, &accept).await
    }

    /// Send `frame` on `conn` and read the response it starts.
    async fn stream_ws(
        &self,
        conn: &mut websocket::Conn,
        frame: String,
        body: &Value,
        auth: &Auth,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> Streamed {
        use tokio_tungstenite::tungstenite::Message;
        match watched(conn.ws.send(Message::text(frame)), cancel, "send timed out").await {
            Err(e) => return Streamed::Failed(e),
            Ok(Err(_)) => return Streamed::Closed,
            Ok(Ok(())) => {}
        }
        let usage_fetch = self.usage_fetch(auth);
        let mut call = Call::new(body["model"].as_str().unwrap_or(self.model()));
        if let Err(early) = self
            .read_ws(&mut conn.ws, &mut call, on_delta, cancel)
            .await
        {
            return early;
        }
        let id = call.id.clone();
        match call.finish(self, body, usage_fetch, on_delta).await {
            Ok(items) => Streamed::Done(items, id),
            Err(e) => Streamed::Failed(e),
        }
    }

    /// Read the events of one response off `ws` into `call`, until it completes or how
    /// the read ended early instead.
    async fn read_ws<S>(
        &self,
        ws: &mut S,
        call: &mut Call,
        on_delta: &mut impl FnMut(Delta),
        cancel: &Arc<AtomicBool>,
    ) -> std::result::Result<(), Streamed>
    where
        S: futures_util::Stream<
                Item = std::result::Result<
                    tokio_tungstenite::tungstenite::Message,
                    tokio_tungstenite::tungstenite::Error,
                >,
            > + Unpin,
    {
        use tokio_tungstenite::tungstenite::Message;
        let mut events = 0;
        let mut ceiling = tokio::time::Instant::now() + STALL_CEILING;
        loop {
            let next = watched_until(ws.next(), cancel, "stream idle for too long", ceiling);
            let message = match next.await {
                Err(e) => return Err(Streamed::Failed(e)),
                Ok(message) => message,
            };
            let received = std::time::Instant::now();
            let text = match message {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Close(_)) | Err(_)) | None => {
                    return Err(match events {
                        0 => Streamed::Closed,
                        _ => Streamed::Failed(Error::Retryable(anyhow!(
                            "the WebSocket closed before response.completed"
                        ))),
                    });
                }
                // Pings are answered by the socket itself as it is read.
                Some(Ok(_)) => continue,
            };
            let Some(event) = parse_event(text.as_str()) else {
                continue;
            };
            events += 1;
            ceiling = tokio::time::Instant::now() + STALL_CEILING;
            if websocket::stale(&event) {
                return Err(Streamed::Stale);
            }
            if let Err(e) = self.take(call, &event, received, true, on_delta) {
                return Err(Streamed::Failed(e));
            }
            if call.completed {
                return Ok(());
            }
        }
    }

    /// Log and report the rate limits a response's headers carry.
    fn read_headers(&self, headers: &reqwest::header::HeaderMap, on_delta: &mut impl FnMut(Delta)) {
        // A debug aid only; a failed write must not fail the call or draw over the TUI.
        if let Some(path) = &self.header_log {
            let _ = limits::log_headers(path, headers);
        }
        if let Some(found) = RateLimits::from_headers(headers, chrono::Utc::now().timestamp()) {
            on_delta(Delta::RateLimits(found));
        }
    }

    /// The credit balance is only in `/wham/usage`, so now and then it is asked for
    /// alongside the stream and reported once the call is done.
    fn usage_fetch(&self, auth: &Auth) -> Option<UsageFetch> {
        limits::due(chrono::Utc::now().timestamp()).then(|| {
            let (http, auth) = (self.http.clone(), auth.clone());
            tokio::spawn(async move { limits::fetch(&http, &auth).await })
        })
    }

    /// Take one stream event into `call`; an error event ends the call with its error.
    fn take(
        &self,
        call: &mut Call,
        event: &Value,
        received: std::time::Instant,
        routed: bool,
        on_delta: &mut impl FnMut(Delta),
    ) -> std::result::Result<(), Error> {
        call.gaps.event(received);
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(
            kind,
            "response.output_text.delta"
                | "response.reasoning_summary_text.delta"
                | "response.function_call_arguments.delta"
                | "response.custom_tool_call_input.delta"
        ) && let Some(text) = event.get("delta").and_then(Value::as_str)
        {
            let key = format!(
                "{kind}:{}:{}:{}",
                event["item_id"], event["content_index"], event["summary_index"]
            );
            if let Some(sample) = call.output.push(received, &call.model, key, text) {
                on_delta(Delta::Output(sample));
            }
        }
        if matches!(
            kind,
            "response.completed" | "response.incomplete" | "response.failed" | "error"
        ) {
            on_delta(Delta::Output(call.output.finish(&call.model).unwrap_or(
                Output::Sample {
                    elapsed: Duration::ZERO,
                    tokens: 0,
                    finished: true,
                },
            )));
        }
        match event.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.created" => {
                if let Some(id) = event.pointer("/response/id").and_then(Value::as_str) {
                    call.id = Some(id.to_string());
                }
            }
            "response.output_item.added" => {
                if let Some(item) = event.get("item")
                    && is_commentary(item)
                    && let Some(id) = item.get("id").and_then(Value::as_str)
                {
                    call.commentary.push(id.to_string());
                }
            }
            "response.output_text.delta" => {
                if let Some(d) = event.get("delta").and_then(Value::as_str) {
                    let id = event.get("item_id").and_then(Value::as_str);
                    on_delta(
                        match id.is_some_and(|id| call.commentary.iter().any(|c| c == id)) {
                            true => Delta::Commentary(d.to_string()),
                            false => Delta::Text(d.to_string()),
                        },
                    );
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(d) = event.get("delta").and_then(Value::as_str) {
                    on_delta(Delta::Reasoning(d.to_string()));
                }
            }
            "response.reasoning_summary_part.added" => {
                on_delta(Delta::Reasoning("\n".to_string()));
            }
            "response.output_item.done" => {
                if let Some(item) = event.get("item") {
                    call.items.push(item.clone());
                }
            }
            // `incomplete` is terminal too: the model stopped at a cap, and what it
            // produced is the answer rather than something to send again.
            "response.completed" | "response.incomplete" => {
                call.completed = true;
                if event.get("type").and_then(Value::as_str) == Some("response.incomplete") {
                    on_delta(Delta::Truncated);
                } else {
                    call.continues = event.pointer("/response/end_turn") == Some(&json!(false));
                }
                if let Some(id) = event.pointer("/response/id").and_then(Value::as_str) {
                    call.id = Some(id.to_string());
                }
                // Some deployments do populate it; prefer their copy when present.
                if let Some(output) = event
                    .pointer("/response/output")
                    .and_then(Value::as_array)
                    .filter(|output| !output.is_empty())
                {
                    call.items = output.clone();
                }
                call.usage = Usage::from_completed(event);
                call.served = event
                    .pointer("/response/service_tier")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            // The same token in band, as the WebSocket transport carries it.
            "response.metadata" if routed => {
                self.observe_turn_state(metadata_turn_state(event));
            }
            "codex.rate_limits" => {
                let now = chrono::Utc::now().timestamp();
                if let Some(found) = RateLimits::from_event(event, now) {
                    on_delta(Delta::RateLimits(found));
                }
            }
            "response.failed" => {
                let error = event.pointer("/response/error").unwrap_or(&Value::Null);
                return Err(failed_in_band(error, "response failed"));
            }
            // The error object is nested on some deployments and the event itself on
            // others.
            "error" => {
                let error = event.get("error").unwrap_or(event);
                return Err(failed_in_band(error, "stream error"));
            }
            _ => {}
        }
        Ok(())
    }

    async fn send(
        &self,
        auth: &Auth,
        body: &Value,
        turn_state: Option<&str>,
        cancel: &Arc<AtomicBool>,
    ) -> std::result::Result<reqwest::Response, Error> {
        let request = self.request(auth, body, turn_state).send();
        watched(request, cancel, "request timed out")
            .await?
            .map_err(|e| {
                let failed = anyhow!("request failed: {e}");
                match offline(&e) {
                    true => Error::Offline(failed),
                    false => Error::Retryable(failed),
                }
            })
    }

    fn request(
        &self,
        auth: &Auth,
        body: &Value,
        turn_state: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let req = self
            .http
            .post(format!("{}/responses", base_url()))
            .header("Content-Type", "application/json")
            .header("Accept", "text/event-stream")
            .header("OpenAI-Beta", "responses=experimental")
            .json(body);
        self.with_headers(req, auth, turn_state)
    }

    /// The headers every Responses request carries, an upgrade included.
    fn with_headers(
        &self,
        mut req: reqwest::RequestBuilder,
        auth: &Auth,
        turn_state: Option<&str>,
    ) -> reqwest::RequestBuilder {
        req = req
            .header("Authorization", format!("Bearer {}", auth.access_token))
            .header("originator", ORIGINATOR)
            .header("session-id", &self.wire_session)
            .header(
                "User-Agent",
                concat!("bhai/", env!("CARGO_PKG_VERSION"), " (codex_cli_rs)"),
            );
        if let Some(account_id) = &auth.account_id {
            req = req.header("ChatGPT-Account-ID", account_id);
        }
        if let Some(turn_state) = turn_state {
            req = req.header(TURN_STATE, turn_state);
        }
        req
    }
}

type UsageFetch = tokio::task::JoinHandle<Result<Value>>;

/// One call's stream, assembled event by event.
struct Call {
    output: crate::speed::Meter,
    model: String,
    /// The ChatGPT backend leaves `response.completed.response.output` empty, so the
    /// output is assembled from the per-item `done` events instead.
    items: Vec<Value>,
    completed: bool,
    continues: bool,
    /// Held until the call succeeds: an error after the terminal event retries the whole
    /// call, and usage reported for an attempt that was sent again is counted twice.
    usage: Option<Usage>,
    /// Ids of the messages in the `commentary` phase. The phase is on the item when it is
    /// added, not on its text deltas.
    commentary: Vec<String>,
    /// The `service_tier` the response says it was served at.
    served: Option<String>,
    gaps: Gaps,
    /// The response's id, which a follow-up on the same socket builds on.
    id: Option<String>,
}

impl Call {
    fn new(model: &str) -> Self {
        Self {
            output: crate::speed::Meter::default(),
            model: model.to_string(),
            items: Vec::new(),
            completed: false,
            continues: false,
            usage: None,
            commentary: Vec::new(),
            served: None,
            gaps: Gaps::new(std::time::Instant::now()),
            id: None,
        }
    }

    /// The output of a completed call, after reporting how it went. `body` is the request
    /// `client` sent, whole, for whether it asked for [`FAST_TIER`].
    async fn finish(
        self,
        client: &Client,
        body: &Value,
        usage_fetch: Option<UsageFetch>,
        on_delta: &mut impl FnMut(Delta),
    ) -> std::result::Result<Vec<Value>, Error> {
        if !self.completed {
            return Err(Error::Retryable(anyhow!(
                "stream ended before response.completed"
            )));
        }
        on_delta(Delta::Stalls(self.gaps.stalls()));
        if let Some(usage) = self.usage {
            on_delta(Delta::Usage(usage));
        }
        if self.continues {
            on_delta(Delta::Continues);
        }
        if let Some(tier) = client.downgraded(body, self.served) {
            on_delta(Delta::Downgraded(tier));
        }
        if let Some(task) = usage_fetch
            && let Ok(Ok(Ok(body))) = tokio::time::timeout(USAGE_WAIT, task).await
            && let Some(found) = RateLimits::from_usage(&body, chrono::Utc::now().timestamp())
        {
            on_delta(Delta::RateLimits(found));
        }
        Ok(self.items)
    }
}

/// How a call on a socket ended.
enum Streamed {
    /// Completed, with its output and the response id, where the backend gave one.
    Done(Vec<Value>, Option<String>),
    /// The socket no longer holds the response the request named.
    Stale,
    /// The socket was closed before any event of the response came back.
    Closed,
    Failed(Error),
}

/// One stream event's JSON, logged for `BHAI_DEBUG_SSE`.
fn parse_event(data: &str) -> Option<Value> {
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    let event = serde_json::from_str::<Value>(data).ok()?;
    debug_log(data);
    Some(event)
}

/// The [`TURN_STATE`] a `response.metadata` event carries in its `headers`.
fn metadata_turn_state(event: &Value) -> Option<&str> {
    let headers = event.get("headers")?.as_object()?;
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(TURN_STATE))?
        .1
        .as_str()
}

/// Whether `delta` shows the model answering, which it does only once the prompt,
/// and so the cached prefix, has been read in.
fn warms(delta: &Delta) -> bool {
    matches!(
        delta,
        Delta::Text(_)
            | Delta::Reasoning(_)
            | Delta::Commentary(_)
            | Delta::Usage(_)
            | Delta::Output(Output::Sample { .. })
    )
}

/// Await `fut` unless the turn is cancelled first; `None` when it was. The flag is
/// polled rather than awaited, since an `AtomicBool` has nothing to wake on, and what is
/// waited on here has no idea an interrupt is pending.
pub(crate) async fn unless_cancelled<T>(
    fut: impl Future<Output = T>,
    cancel: &Arc<AtomicBool>,
) -> Option<T> {
    tokio::pin!(fut);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Ok(done) = tokio::time::timeout(CANCEL_POLL, &mut fut).await {
            return Some(done);
        }
    }
}

/// Await `fut` while watching `cancel`, giving up after [`IDLE_TIMEOUT`] with `idle` as
/// the message. The flag is polled rather than awaited, since an `AtomicBool` has nothing
/// to wake on, and a stream can go a long time between chunks with an interrupt pending.
pub(crate) async fn watched<T>(
    fut: impl Future<Output = T>,
    cancel: &Arc<AtomicBool>,
    idle: &str,
) -> std::result::Result<T, Error> {
    waited(
        fut,
        cancel,
        tokio::time::Instant::now() + IDLE_TIMEOUT,
        idle,
    )
    .await
}

/// [`watched`], also giving up at `ceiling` however recently the stream sent a byte.
async fn watched_until<T>(
    fut: impl Future<Output = T>,
    cancel: &Arc<AtomicBool>,
    idle: &str,
    ceiling: tokio::time::Instant,
) -> std::result::Result<T, Error> {
    let deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
    match ceiling < deadline {
        true => waited(fut, cancel, ceiling, "stream sent no events for too long").await,
        false => waited(fut, cancel, deadline, idle).await,
    }
}

async fn waited<T>(
    fut: impl Future<Output = T>,
    cancel: &Arc<AtomicBool>,
    deadline: tokio::time::Instant,
    idle: &str,
) -> std::result::Result<T, Error> {
    tokio::pin!(fut);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Interrupted);
        }
        let until = (tokio::time::Instant::now() + CANCEL_POLL).min(deadline);
        match tokio::time::timeout_at(until, &mut fut).await {
            Ok(done) => return Ok(done),
            Err(_) if until == deadline => return Err(Error::Retryable(anyhow!("{idle}"))),
            Err(_) => {}
        }
    }
}

/// The next complete line in `buf`, removed from it. Decoding is per line and not per
/// chunk, since a network chunk can end in the middle of a multi-byte character.
pub(crate) fn take_line(buf: &mut Vec<u8>) -> Option<String> {
    let nl = buf.iter().position(|b| *b == b'\n')?;
    let line = String::from_utf8_lossy(&buf[..nl]).into_owned();
    buf.drain(..=nl);
    Some(line)
}

/// A fresh guard for `conversation`, logging under its owning session.
fn guard(conversation: &str, session: &str, strict: bool) -> Arc<Mutex<CacheGuard>> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let log = crate::sessions::debug_dir(&cwd, session).join("cache.jsonl");
    Arc::new(Mutex::new(CacheGuard::new(conversation, Some(log), strict)))
}

/// The Responses API request body for one model call.
pub fn request_body(
    model: &str,
    effort: &str,
    cache_key: &str,
    instructions: &str,
    tools: &[Value],
    input: &[Value],
) -> Value {
    json!({
        "model": model,
        "instructions": instructions,
        "input": crate::tools::timed_input(input),
        "tools": tools,
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "reasoning": { "effort": effort, "summary": "auto" },
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
        "prompt_cache_key": cache_key,
    })
}

/// `body` asking for [`FAST_TIER`] when `fast`. Off, the field is left out rather than
/// sent as `default`, so the request is what it was before `/fast` existed.
pub fn with_tier(mut body: Value, fast: bool) -> Value {
    if fast {
        body["service_tier"] = json!(FAST_TIER);
    }
    body
}

/// `body` with `tool_choice` in place of `auto`, when there is one.
pub fn with_tool_choice(mut body: Value, tool_choice: Option<&Value>) -> Value {
    if let Some(choice) = tool_choice {
        body["tool_choice"] = choice.clone();
    }
    body
}

/// `body` with its output capped at `cap` tokens, reasoning included, when there is a cap.
pub fn with_output_cap(mut body: Value, cap: Option<u64>) -> Value {
    if let Some(cap) = cap {
        body["max_output_tokens"] = json!(cap);
    }
    body
}

/// Whether `e` is the backend refusing an output cap, which some deployments take no
/// field for.
pub fn cap_refused(e: &anyhow::Error) -> bool {
    bad_request(e) && format!("{e:#}").contains("max_output_tokens")
}

/// `body` with whichever of `controls` are set.
pub fn with_controls(mut body: Value, controls: &Controls) -> Value {
    if let Some(context) = &controls.reasoning_context {
        body["reasoning"]["context"] = json!(context);
    }
    if let Some(verbosity) = &controls.verbosity {
        body["text"] = json!({ "verbosity": verbosity });
    }
    body
}

/// Whether `item` is a message the model wrote in the `commentary` phase.
pub(crate) fn is_commentary(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("message")
        && item.get("phase").and_then(Value::as_str) == Some("commentary")
}

/// The assistant's text across the output items of one call.
fn output_text(items: &[Value]) -> String {
    items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect()
}

pub(crate) enum Error {
    Retryable(anyhow::Error),
    /// Retryable, once the wait the backend asked for is up.
    RetryAfter(anyhow::Error, Duration),
    /// The socket would not open: no route, DNS, or connect timeout. The turn waits for
    /// the network rather than spending a retry on a call that cannot leave the machine.
    Offline(anyhow::Error),
    Fatal(anyhow::Error),
    Interrupted,
}

/// How a wait for the network to come back ended.
enum Offline {
    /// The backend answered a probe again.
    Back,
    /// The user interrupted the wait.
    Interrupted,
    /// The hard cap passed with the network still down; this is how long it waited.
    GaveUp(Duration),
}

/// Whether a transport failure is the socket not opening, as opposed to the backend
/// answering with an error. DNS and connect refusals surface as connect errors; a probe
/// or request that times out at the transport is treated the same, since it never got a
/// reply either.
pub(crate) fn offline(e: &reqwest::Error) -> bool {
    e.is_connect() || e.is_timeout()
}

/// What a failed call should lead to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Class {
    Retry,
    Fatal,
    /// The request itself was refused; see [`BadRequest`].
    BadRequest,
    /// The request is longer than the context window; see [`ContextOverflow`].
    Overflow,
    Unauthorized,
}

/// Classify a failure by its HTTP status, `None` for one reported inside the stream,
/// and the error object the backend sent with it. A known code decides before the
/// status: ChatGPT's spent usage limit is a 429, and sending it again cannot help.
pub(crate) fn classify(status: Option<u16>, error: &Value) -> Class {
    if status == Some(401) {
        return Class::Unauthorized;
    }
    let codes = ["code", "type"].map(|key| error.get(key).and_then(Value::as_str));
    let known = |table: &[&str]| codes.iter().flatten().any(|code| table.contains(code));
    if known(&[OVERFLOW_CODE]) {
        return Class::Overflow;
    }
    if known(&TERMINAL_CODES) {
        return Class::Fatal;
    }
    if known(&TRANSIENT_CODES) {
        return Class::Retry;
    }
    if codes.contains(&Some("invalid_prompt")) {
        return Class::BadRequest;
    }
    match status {
        None => Class::Retry,
        Some(429) => Class::Retry,
        Some(code) if code >= 500 => Class::Retry,
        Some(400) => Class::BadRequest,
        Some(_) => Class::Fatal,
    }
}

/// The error for a `response.failed` or `error` event carrying `error`.
fn failed_in_band(error: &Value, fallback: &str) -> Error {
    let msg = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(fallback);
    match classify(None, error) {
        Class::Retry => Error::Retryable(anyhow!("{msg}")),
        Class::BadRequest => Error::Fatal(BadRequest(msg.to_string()).into()),
        Class::Overflow => Error::Fatal(ContextOverflow(msg.to_string()).into()),
        Class::Fatal | Class::Unauthorized => Error::Fatal(anyhow!("{msg}")),
    }
}

/// The wait a failed response asks for: `retry-after-ms`, else `retry-after` in seconds.
/// The HTTP-date form of `retry-after` is not read.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let number = |name: &str| {
        headers
            .get(name)?
            .to_str()
            .ok()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    number("retry-after-ms")
        .map(|ms| ms / 1000.0)
        .or_else(|| number("retry-after"))
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
}

/// `base` scaled into 80-120% by `unit`, a number in `[0, 1)`, so children that failed
/// on the same 5xx do not all retry at the same moment.
fn jitter(base: Duration, unit: f64) -> Duration {
    base.mul_f64(0.8 + 0.4 * unit.clamp(0.0, 1.0))
}

/// A random number in `[0, 1)`, off the low 48 bits of a v4 uuid, all of them random;
/// the version and variant bits sit above them.
fn random_unit() -> f64 {
    const BITS: u32 = 48;
    (uuid::Uuid::new_v4().as_u128() & ((1 << BITS) - 1)) as f64 / (1u64 << BITS) as f64
}

/// Set `BHAI_DEBUG_SSE=/path/to/file` to append every raw stream event, for when the
/// backend changes shape under you.
fn debug_log(line: &str) {
    let Ok(path) = std::env::var("BHAI_DEBUG_SSE") else {
        return;
    };
    if let Ok(mut file) = crate::sessions::private_append(std::path::Path::new(&path)) {
        use std::io::Write;
        let _ = writeln!(file, "{line}");
    }
}

fn api_error_message(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.pointer("/error/message")
        .or_else(|| v.pointer("/detail"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Model and reasoning effort: the environment first, then bhai's own config, then
/// whatever `~/.codex/config.toml` has at top level. The last of those is deliberately
/// a line scan rather than a TOML dependency.
fn model_settings(choice: &Choice) -> (String, String) {
    configured_model_settings(&Choice {
        model: env("BHAI_MODEL").or_else(|| choice.model.clone()),
        effort: env("BHAI_EFFORT").or_else(|| choice.effort.clone()),
        ..choice.clone()
    })
}

/// Whether startup has a model configured, rather than the library's fallback.
pub(crate) fn has_configured_model(choice: &Choice) -> bool {
    env("BHAI_MODEL").is_some() || configured_settings(choice).0.is_some()
}

/// Config defaults, including the Codex fallback but not environment overrides.
pub(crate) fn configured_model_settings(choice: &Choice) -> (String, String) {
    let (model, effort) = configured_settings(choice);
    (
        model.unwrap_or_else(|| DEFAULT_MODEL.to_string()),
        effort.unwrap_or_else(|| DEFAULT_EFFORT.to_string()),
    )
}

fn configured_settings(choice: &Choice) -> (Option<String>, Option<String>) {
    let mut model = choice.model.clone();
    let mut effort = choice.effort.clone();
    if model.is_none() || effort.is_none() {
        let config = auth::codex_home()
            .ok()
            .and_then(|home| std::fs::read_to_string(home.join("config.toml")).ok())
            .unwrap_or_default();
        for line in config.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                break; // top-level keys only
            }
            if let Some(v) = toml_string(line, "model") {
                model.get_or_insert(v);
            } else if let Some(v) = toml_string(line, "model_reasoning_effort") {
                effort.get_or_insert(v);
            }
        }
    }

    (model, effort)
}

/// An environment variable, where it is set to something.
fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.trim().is_empty())
}

/// The outer bound on waiting for the network, from `BHAI_OFFLINE_WAIT_SECS` or the
/// default hard cap. Zero turns the wait off, so the first offline error fails at once.
fn offline_hard_cap() -> Duration {
    env("BHAI_OFFLINE_WAIT_SECS")
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(OFFLINE_HARD_CAP)
}

fn toml_string(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim();
    Some(rest.trim_matches('"').to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_samples_use_arrival_time_and_end_before_call_bookkeeping() {
        let client = Client::new(&Choice::default()).unwrap();
        let mut call = Call::new("gpt-6-luna");
        let start = std::time::Instant::now();
        let mut samples = Vec::new();
        let mut receive = |delta| {
            if let Delta::Output(sample) = delta {
                samples.push(sample);
            }
        };
        for (ms, event) in [
            (0, json!({"type":"response.created"})),
            (
                100,
                json!({"type":"response.output_text.delta", "delta":""}),
            ),
            (100, json!({"type":"response.reasoning_summary_part.added"})),
            (
                1000,
                json!({"type":"response.output_text.delta", "item_id":"text", "delta":"hel"}),
            ),
            (
                1000,
                json!({"type":"response.output_text.delta", "item_id":"text", "delta":"lo"}),
            ),
            (
                1500,
                json!({"type":"response.function_call_arguments.delta", "item_id":"tool", "delta":"{"}),
            ),
            (
                1600,
                json!({"type":"response.function_call_arguments.delta", "item_id":"tool", "delta":"}"}),
            ),
            (
                1700,
                json!({"type":"response.custom_tool_call_input.delta", "item_id":"custom", "delta":"test"}),
            ),
            (
                3000,
                json!({"type":"response.completed", "response":{"usage":{"output_tokens":999,"output_tokens_details":{"reasoning_tokens":990}}}}),
            ),
        ] {
            assert!(
                client
                    .take(
                        &mut call,
                        &event,
                        start + Duration::from_millis(ms),
                        false,
                        &mut receive,
                    )
                    .is_ok()
            );
        }
        assert_eq!(
            samples.first(),
            Some(&Output::Sample {
                elapsed: Duration::ZERO,
                tokens: 1,
                finished: false
            })
        );
        assert_eq!(
            samples.last(),
            Some(&Output::Sample {
                elapsed: Duration::from_millis(700),
                tokens: 3,
                finished: true
            })
        );
        assert!(call.completed);
    }

    #[test]
    fn only_an_answer_warms_the_prefix() {
        let sample = Output::Sample {
            elapsed: Duration::ZERO,
            tokens: 1,
            finished: false,
        };
        for delta in [
            Delta::Text("a".to_string()),
            Delta::Reasoning("a".to_string()),
            Delta::Usage(Usage::default()),
            Delta::Output(sample),
        ] {
            assert!(warms(&delta), "{delta:?}");
        }
        for delta in [
            Delta::Output(Output::Waiting),
            Delta::Output(Output::Stopped),
            Delta::Cache(None),
            Delta::Notice("x".to_string()),
        ] {
            assert!(!warms(&delta), "{delta:?}");
        }
    }

    #[test]
    fn the_stagger_is_off_unless_the_config_turns_it_on() {
        assert!(Client::new(&Choice::default()).unwrap().stagger.is_none());
        let on = Client::new(&Choice {
            stagger: true,
            ..Choice::default()
        })
        .unwrap();
        let child = on.for_child(&crate::identity::Identity::default());
        assert!(Arc::ptr_eq(
            on.stagger.as_ref().unwrap(),
            child.stagger.as_ref().unwrap()
        ));
    }

    #[tokio::test]
    async fn a_cancelled_attempt_stops_output_before_returning() {
        let client = Client::new(&Choice::default()).unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let mut samples = Vec::new();
        let result = client
            .attempt(
                Provider::Ollama,
                &json!({}),
                false,
                &mut |delta| {
                    if let Delta::Output(sample) = delta {
                        samples.push(sample);
                    }
                },
                &cancel,
            )
            .await;
        assert!(matches!(result, Err(Error::Interrupted)));
        assert_eq!(samples, [Output::Waiting, Output::Stopped]);
    }

    #[test]
    fn an_output_free_terminal_event_clears_the_wait_without_inventing_tokens() {
        let client = Client::new(&Choice::default()).unwrap();
        for kind in [
            "response.completed",
            "response.incomplete",
            "response.failed",
            "error",
        ] {
            let mut call = Call::new("gpt-6-luna");
            let mut samples = Vec::new();
            let _ = client.take(
                &mut call,
                &json!({"type":kind}),
                std::time::Instant::now(),
                false,
                &mut |delta| {
                    if let Delta::Output(sample) = delta {
                        samples.push(sample);
                    }
                },
            );
            assert_eq!(
                samples,
                [Output::Sample {
                    elapsed: Duration::ZERO,
                    tokens: 0,
                    finished: true
                }]
            );
        }
    }

    #[test]
    fn gaps_count_the_silences_after_the_first_event() {
        let start = std::time::Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut gaps = Gaps::new(start);
        for at in [700, 710, 770, 900, 1200, 1210] {
            gaps.event(ms(at));
        }
        assert_eq!(
            gaps.stalls(),
            Stalls {
                first_ms: 700,
                longest_ms: 300,
                over_50ms: 3,
                over_100ms: 2,
                over_250ms: 1,
            }
        );
    }

    #[test]
    fn a_character_split_across_chunks_is_decoded_whole() {
        let text = "data: {\"delta\":\"🙂\"}\n";
        let split = text.find('🙂').unwrap() + 2;
        let mut buf = text.as_bytes()[..split].to_vec();
        assert_eq!(take_line(&mut buf), None);
        buf.extend_from_slice(&text.as_bytes()[split..]);
        assert_eq!(
            take_line(&mut buf).as_deref(),
            Some("data: {\"delta\":\"🙂\"}")
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn an_ollama_call_says_how_much_context_it_wants() {
        let ollama = || {
            Client::new(&Choice::default())
                .unwrap()
                .with_overrides(Some("ollama:gemma4:e2b".to_string()), None)
        };
        // Unset, the server would apply its own 4096 and truncate the instructions.
        let assumed = ollama().body("be brief", &[], &[]);
        assert_eq!(assumed["options"]["num_ctx"], compact::OLLAMA_WINDOW);
        // The configured window wins, so compaction and the server agree on what fits.
        let configured = ollama().with_window(Some(8192)).body("be brief", &[], &[]);
        assert_eq!(configured["options"]["num_ctx"], 8192);
    }

    /// Events every 100 s until 700 s in, with a keepalive every 10 s between and after:
    /// each one rearms the idle timeout, so only the ceiling can end the call.
    fn pinging<T>(event: fn() -> T, ping: fn() -> T) -> impl futures_util::Stream<Item = T> {
        futures_util::stream::unfold(0u64, move |n| async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let at = (n + 1) * 10;
            let item = match at <= 700 && at % 100 == 0 {
                true => event(),
                false => ping(),
            };
            Some((item, n + 1))
        })
    }

    fn stalled_at(started: tokio::time::Instant, message: &str) {
        let elapsed = started.elapsed();
        assert_eq!(message, "stream sent no events for too long");
        assert!(
            elapsed >= Duration::from_secs(700) + STALL_CEILING,
            "{elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(710) + STALL_CEILING,
            "{elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_sse_stream_of_only_keepalives_is_stalled_after_the_ceiling() {
        type Chunk = std::result::Result<Vec<u8>, std::convert::Infallible>;
        let event: fn() -> Chunk = || Ok(b"data: {\"type\":\"response.in_progress\"}\n\n".to_vec());
        let ping: fn() -> Chunk = || Ok(b": ping\n\n".to_vec());
        let client = Client::new(&Choice::default()).unwrap();
        let mut call = Call::new("gpt-6-luna");
        let cancel = Arc::new(AtomicBool::new(false));
        let started = tokio::time::Instant::now();
        let mut on_delta = |_| {};
        let stream = pinging(event, ping);
        let read = client.read_sse(stream, &mut call, false, &mut on_delta, &cancel);
        let Err(Error::Retryable(e)) = read.await else {
            panic!("a pinging stream was read to its end");
        };
        stalled_at(started, &e.to_string());
    }

    #[tokio::test(start_paused = true)]
    async fn a_websocket_of_only_pings_is_stalled_after_the_ceiling() {
        use tokio_tungstenite::tungstenite::{self, Message};
        type Frame = std::result::Result<Message, tungstenite::Error>;
        let event: fn() -> Frame = || Ok(Message::text(r#"{"type":"response.in_progress"}"#));
        let ping: fn() -> Frame = || Ok(Message::Ping(Default::default()));
        let client = Client::new(&Choice::default()).unwrap();
        let mut call = Call::new("gpt-6-luna");
        let cancel = Arc::new(AtomicBool::new(false));
        let started = tokio::time::Instant::now();
        let mut ws = Box::pin(pinging(event, ping));
        let mut on_delta = |_| {};
        let read = client.read_ws(&mut ws, &mut call, &mut on_delta, &cancel);
        let Err(Streamed::Failed(Error::Retryable(e))) = read.await else {
            panic!("a pinging socket did not fail as stalled");
        };
        stalled_at(started, &e.to_string());
    }

    #[tokio::test]
    async fn a_watched_wait_gives_up_as_soon_as_the_turn_is_cancelled() {
        let cancel = Arc::new(AtomicBool::new(true));
        let waited = watched(std::future::pending::<()>(), &cancel, "idle").await;
        assert!(matches!(waited, Err(Error::Interrupted)));
    }

    /// The retry backoff is the case: a sleep knows nothing about an interrupt, and
    /// waiting it out is a second of a spinner the user has already asked to stop.
    #[tokio::test]
    async fn a_wait_that_cannot_be_cancelled_ends_with_the_interrupt() {
        let cancel = Arc::new(AtomicBool::new(false));
        let interrupting = tokio::spawn({
            let cancel = Arc::clone(&cancel);
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                cancel.store(true, Ordering::Relaxed);
            }
        });
        let slept = unless_cancelled(tokio::time::sleep(Duration::from_secs(30)), &cancel).await;
        interrupting.await.unwrap();
        assert!(slept.is_none());
    }

    #[test]
    fn usage_is_read_from_response_completed() {
        let event: Value = serde_json::from_str(
            r#"{"type":"response.completed","response":{"id":"r1","output":[],"usage":{
                "input_tokens":1200,"input_tokens_details":{"cached_tokens":900},
                "output_tokens":80,"output_tokens_details":{"reasoning_tokens":64},
                "total_tokens":1280}}}"#,
        )
        .unwrap();
        let usage = Usage::from_completed(&event).unwrap();
        assert_eq!(
            usage,
            Usage {
                input: 1200,
                cached: 900,
                cache_write: 0,
                output: 80,
                reasoning: 64,
            }
        );
        assert_eq!(usage.cache_rate(), Some(75.0));
    }

    #[test]
    fn a_turn_keeps_its_first_routing_token_until_the_next_turn() {
        let client = Client::new(&Choice::default()).unwrap();
        let clone = client.clone();
        client.observe_turn_state(None);
        client.observe_turn_state(Some(""));
        assert_eq!(client.turn_state(), None);
        client.observe_turn_state(Some("first"));
        clone.observe_turn_state(Some("second"));
        assert_eq!(clone.turn_state().as_deref(), Some("first"));
        let child = client.for_child(&crate::identity::Identity::default());
        assert_eq!(child.turn_state(), None);
        clone.begin_turn();
        assert_eq!(client.turn_state(), None);
    }

    #[test]
    fn the_routing_token_is_read_from_a_metadata_event() {
        let event = json!({
            "type": "response.metadata",
            "headers": { "X-Codex-Turn-State": "sticky", "x-other": "no" }
        });
        assert_eq!(metadata_turn_state(&event), Some("sticky"));
        let without = json!({ "type": "response.metadata", "headers": { "x-other": "no" } });
        assert_eq!(metadata_turn_state(&without), None);
    }

    #[test]
    fn a_forked_session_keeps_the_cache_key_it_was_copied_with() {
        let client = Client::new(&Choice::default()).unwrap();
        let resumed = client.clone().with_session("fork").with_cache_key(None);
        assert_eq!(resumed.cache_key, "fork");
        let forked = client.with_session("fork").with_cache_key(Some("parent"));
        assert_eq!(
            (forked.session_id(), forked.cache_key.as_str()),
            ("fork", "parent")
        );
        assert_eq!(forked.wire_session, "parent");
        assert_eq!(resumed.wire_session, "fork");
    }

    #[test]
    fn cache_diagnostics_follow_session_identity_not_the_cache_key() {
        let cwd = std::env::current_dir().unwrap();
        let first = Client::new(&Choice::default()).unwrap();
        let second = Client::new(&Choice::default())
            .unwrap()
            .with_cache_key(Some(first.session_id()));
        uuid::Uuid::parse_str(first.session_id()).unwrap();
        uuid::Uuid::parse_str(second.session_id()).unwrap();
        assert_ne!(first.session_id(), second.session_id());
        let child = second.for_child(&crate::identity::Identity::default());
        for client in [&first, &second, &child] {
            let mut guard = client.guard.lock().unwrap();
            guard
                .check(&request_body("m", "e", "k", "original", &[], &[]))
                .unwrap();
            guard
                .check(&request_body("m", "e", "k", "changed", &[], &[]))
                .unwrap();
        }
        for (client, other) in [(&first, &second), (&second, &first)] {
            let root = crate::sessions::state_dir(&cwd, client.session_id());
            let log = std::fs::read_to_string(root.join("debug/cache.jsonl")).unwrap();
            assert!(log.contains(client.session_id()), "{log}");
            assert!(!log.contains(other.session_id()), "{log}");
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_child_has_its_own_cache_key_and_guard() {
        let parent = Client::new(&Choice::default()).unwrap().strict_cache(true);
        let identity = crate::identity::Identity {
            name: "reader".to_string(),
            ..crate::identity::Identity::default()
        };
        let child = parent.for_child(&identity);
        assert_ne!(child.cache_key, parent.cache_key);
        assert!(!Arc::ptr_eq(&child.guard, &parent.guard));
        assert!(child.guard.lock().unwrap().strict());
        let body = request_body("m", "e", "k", "i", &[], &[]);
        parent.guard.lock().unwrap().check(&body).unwrap();
        let other = request_body("m", "e", "k", "changed", &[], &[]);
        assert_eq!(child.guard.lock().unwrap().check(&other).unwrap(), None);
    }

    /// The backend serves a cached prefix by the `session-id` header, so a fork keeps it,
    /// and everything the request body is built from but `tool_choice`.
    #[test]
    fn a_fork_sends_the_parents_request_with_its_own_tool_choice_and_guard() {
        let parent = Client::new(&Choice::default()).unwrap().strict_cache(true);
        let choice = json!({"type": "allowed_tools", "mode": "auto", "tools": []});
        parent.observe_turn_state(Some("parent"));
        let fork = parent.for_fork(choice.clone());
        assert_eq!(fork.session_id, parent.session_id);
        assert_eq!(fork.cache_key, parent.cache_key);
        assert!(fork.is_child && !parent.is_child);
        assert!(!Arc::ptr_eq(&fork.guard, &parent.guard));
        // It goes where the parent's prefix is cached, on a token of its own after.
        assert!(!Arc::ptr_eq(&fork.turn_state, &parent.turn_state));
        fork.begin_turn();
        assert_eq!(fork.turn_state().as_deref(), Some("parent"));
        parent.begin_turn();
        assert_eq!(fork.turn_state().as_deref(), Some("parent"));
        let unrouted = parent.for_fork(choice.clone());
        unrouted.begin_turn();
        assert_eq!(unrouted.turn_state(), None);
        assert!(fork.guard.lock().unwrap().strict());
        let tools = [json!({"type": "function", "name": "read"})];
        let input = [json!({"type": "message", "role": "user", "content": "go"})];
        let sent = parent.body("i", &tools, &input);
        let forked = fork.body("i", &tools, &input);
        assert_eq!(forked["tool_choice"], choice);
        assert_eq!(sent["tool_choice"], "auto");
        let mut without = forked.as_object().unwrap().clone();
        without.insert("tool_choice".to_string(), json!("auto"));
        assert_eq!(Value::Object(without), sent);
        // Its guard holds `tool_choice` fixed and takes its next request as an append.
        fork.guard.lock().unwrap().check(&forked).unwrap();
        let next = fork.body("i", &tools, &[input[0].clone(), input[0].clone()]);
        assert_eq!(fork.guard.lock().unwrap().check(&next).unwrap(), None);
    }

    #[test]
    fn only_the_gpt6_family_takes_effort_updates() {
        for model in ["gpt-6", "gpt-6-astra", "gpt-6-sol", "gpt-6-luna", "gpt-6.1"] {
            assert!(takes_effort_updates(model), "{model}");
        }
        for model in ["gpt-5.6-sol", "gpt-5.5", "gpt-60", "ollama:gpt-6-sol"] {
            assert!(!takes_effort_updates(model), "{model}");
        }
    }

    #[test]
    fn the_last_update_is_the_effort_announced() {
        let say = json!({"type": "message", "role": "user", "content": []});
        assert_eq!(announced_effort(std::slice::from_ref(&say)), None);
        let history = [
            effort_update("high"),
            say.clone(),
            effort_update("low"),
            say,
        ];
        assert_eq!(announced_effort(&history), Some("low"));
    }

    #[test]
    fn a_gpt6_effort_change_keeps_the_request_and_its_guard() {
        let client = Client::new(&Choice::default())
            .unwrap()
            .with_overrides(Some("gpt-6-sol".to_string()), Some("medium".to_string()));
        let body = request_body("gpt-6-sol", "medium", "k", "i", &[], &[]);
        client.guard.lock().unwrap().check(&body).unwrap();
        let switched = client.switch("gpt-6-sol", "xhigh");
        assert_eq!(
            (switched.effort(), switched.effort_in_force()),
            ("medium", "xhigh")
        );
        // Not reset: the next request is checked against the last one as usual.
        let next = request_body(
            "gpt-6-sol",
            "medium",
            "k",
            "i",
            &[],
            &[effort_update("xhigh")],
        );
        assert_eq!(switched.guard.lock().unwrap().check(&next).unwrap(), None);
        // A child's conversation is its own, so it asks for the effort outright.
        let child = switched.for_child(&crate::identity::Identity::default());
        assert_eq!(
            (child.effort(), child.effort_in_force()),
            ("xhigh", "xhigh")
        );
    }

    #[test]
    fn a_failure_is_classified_by_its_code_before_its_status() {
        let code = |c: &str| json!({ "code": c, "message": "m" });
        let typed = |t: &str| json!({ "type": t, "message": "m" });
        let cases: [(Option<u16>, Value, Class); 18] = [
            (Some(401), code("server_error"), Class::Unauthorized),
            (Some(429), Value::Null, Class::Retry),
            (Some(429), typed("usage_limit_reached"), Class::Fatal),
            (Some(429), code("rate_limit_exceeded"), Class::Retry),
            (Some(429), code("insufficient_quota"), Class::Fatal),
            (Some(500), Value::Null, Class::Retry),
            (Some(503), code("server_is_overloaded"), Class::Retry),
            (Some(400), Value::Null, Class::BadRequest),
            (Some(400), code("context_length_exceeded"), Class::Overflow),
            (Some(400), typed("context_length_exceeded"), Class::Overflow),
            (Some(400), code("invalid_prompt"), Class::BadRequest),
            (Some(403), Value::Null, Class::Fatal),
            (Some(404), code("anything"), Class::Fatal),
            (None, Value::Null, Class::Retry),
            (None, code("server_error"), Class::Retry),
            (None, code("context_length_exceeded"), Class::Overflow),
            (None, code("cyber_policy"), Class::Fatal),
            (None, typed("usage_not_included"), Class::Fatal),
        ];
        for (status, error, want) in cases {
            assert_eq!(classify(status, &error), want, "{status:?} {error}");
        }
    }

    #[test]
    fn a_credentials_failure_is_marked_and_says_so_first() {
        let e = anyhow!("token refresh failed (400): bad.").context(AuthFailed);
        assert_eq!(
            format!("{e:#}"),
            format!("{AUTH_FAILED}: token refresh failed (400): bad.")
        );
        assert!(auth_failed(&e));
        assert!(auth_failed(&e.context("the turn")), "under more context");
        assert!(!auth_failed(&anyhow!("500: overloaded")));
    }

    #[test]
    fn an_in_band_terminal_code_is_not_sent_again() {
        let failed = json!({ "code": "context_length_exceeded", "message": "too long" });
        let Error::Fatal(e) = failed_in_band(&failed, "x") else {
            panic!("retried");
        };
        assert_eq!(e.to_string(), "too long");
        assert!(!bad_request(&e));
        assert!(context_overflow(&e));
        let quota = json!({ "code": "insufficient_quota", "message": "spent" });
        assert!(matches!(failed_in_band(&quota, "x"), Error::Fatal(e) if !context_overflow(&e)));
        let refused = json!({ "code": "invalid_prompt", "message": "no" });
        assert!(matches!(failed_in_band(&refused, "x"), Error::Fatal(e) if bad_request(&e)));
        let overloaded = json!({ "type": "error", "code": "slow_down" });
        assert!(matches!(
            failed_in_band(&overloaded, "stream error"),
            Error::Retryable(e) if e.to_string() == "stream error"
        ));
    }

    #[test]
    fn retry_after_is_read_in_milliseconds_or_seconds() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (k, v) in pairs {
                map.insert(*k, HeaderValue::from_static(v));
            }
            map
        };
        assert_eq!(retry_after(&headers(&[])), None);
        assert_eq!(
            retry_after(&headers(&[("retry-after", "2")])),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            retry_after(&headers(&[("retry-after", "1.5")])),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            retry_after(&headers(&[("retry-after-ms", "250"), ("retry-after", "9")])),
            Some(Duration::from_millis(250))
        );
        let date = [("retry-after", "Wed, 21 Oct 2015 07:28:00 GMT")];
        assert_eq!(retry_after(&headers(&date)), None);
        assert_eq!(retry_after(&headers(&[("retry-after", "-1")])), None);
    }

    #[test]
    fn jitter_stays_within_a_fifth_of_the_backoff() {
        let base = Duration::from_millis(1000);
        assert_eq!(jitter(base, 0.0), Duration::from_millis(800));
        assert_eq!(jitter(base, 0.5), Duration::from_millis(1000));
        assert!(jitter(base, 0.999_999) < Duration::from_millis(1200));
        for _ in 0..1000 {
            let unit = random_unit();
            assert!((0.0..1.0).contains(&unit), "{unit}");
        }
        // Two draws in a row are not the same number.
        assert_ne!(random_unit(), random_unit());
    }

    #[test]
    fn a_missing_usage_block_is_unknown_and_a_missing_field_is_zero() {
        for usage in [json!(null), json!("n/a")] {
            let event = json!({"type": "response.completed", "response": {"usage": usage}});
            assert_eq!(Usage::from_completed(&event), None);
        }
        assert_eq!(
            Usage::from_completed(&json!({"type": "response.completed"})),
            None
        );
        let usage =
            Usage::from_completed(&json!({"response": {"usage": {"input_tokens": 0}}})).unwrap();
        assert_eq!(usage, Usage::default());
        assert_eq!(usage.cache_rate(), None);
    }

    #[test]
    fn cache_writes_are_read_when_sent() {
        let event = json!({"response": {"usage": {
            "input_tokens": 1000,
            "input_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 800},
        }}});
        let usage = Usage::from_completed(&event).unwrap();
        assert_eq!((usage.cached, usage.cache_write), (200, 800));
    }

    #[test]
    fn fast_asks_for_the_priority_tier_and_off_sends_no_tier() {
        let client = Client::new(&Choice::default())
            .unwrap()
            .with_overrides(Some("gpt-5.5".to_string()), Some("medium".to_string()));
        assert!(!client.fast());
        assert!(client.body("i", &[], &[]).get("service_tier").is_none());

        assert!(client.set_fast(true));
        assert_eq!(client.body("i", &[], &[])["service_tier"], FAST_TIER);
        // A switch and a child are the same session, so they follow the one switch.
        let switched = client.switch("gpt-5.4", "high");
        let child = client.for_child(&crate::identity::Identity::default());
        assert_eq!(switched.body("i", &[], &[])["service_tier"], FAST_TIER);
        assert_eq!(child.body("i", &[], &[])["service_tier"], FAST_TIER);

        assert!(!client.set_fast(false));
        assert!(child.body("i", &[], &[]).get("service_tier").is_none());
    }

    #[test]
    fn saved_message_times_reach_both_backends_without_metadata_fields() {
        let input = vec![json!({
            "type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "build"}],
            "bhai_local_time": "10/10/2026 01:02:03 +05:30",
        })];
        let body = request_body("model", "medium", "key", "", &[], &input);
        assert!(body["input"][0].get("bhai_local_time").is_none());
        assert_eq!(
            body["input"][0]["content"][1]["text"],
            "\n[local time: 10/10/2026 01:02:03 +05:30]"
        );
        let messages = crate::ollama::messages("", &input);
        assert_eq!(
            messages[0]["content"],
            "build\n[local time: 10/10/2026 01:02:03 +05:30]"
        );
        assert_eq!(input[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(
            request_body("model", "medium", "key", "", &[], &input),
            body
        );
    }

    #[test]
    fn request_controls_are_sent_only_when_set_and_only_to_codex() {
        let plain = Client::new(&Choice::default())
            .unwrap()
            .with_overrides(Some("gpt-5.5".to_string()), None)
            .body("i", &[], &[]);
        // Off by default, so the request keeps the shape its cached prefix was written in.
        assert!(plain.get("text").is_none(), "{plain}");
        assert_eq!(plain["reasoning"].as_object().unwrap().len(), 2, "{plain}");

        let choice = Choice {
            reasoning_context: Some("all_turns".to_string()),
            verbosity: Some("low".to_string()),
            ..Choice::default()
        };
        let client = Client::new(&choice)
            .unwrap()
            .with_overrides(Some("gpt-5.5".to_string()), None);
        let body = client.body("i", &[], &[]);
        assert_eq!(body["reasoning"]["context"], "all_turns");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(body["text"], json!({ "verbosity": "low" }));
        // A child and a switch are the same session, so they send the same shape.
        let child = client.for_child(&crate::identity::Identity::default());
        assert_eq!(child.body("i", &[], &[])["text"]["verbosity"], "low");
        let switched = client.switch("gpt-5.4", "high");
        assert_eq!(
            switched.body("i", &[], &[])["reasoning"]["context"],
            "all_turns"
        );

        let ollama = Client::new(&choice)
            .unwrap()
            .with_overrides(Some("ollama:gemma4:e2b".to_string()), None)
            .body("i", &[], &[]);
        assert!(ollama.get("text").is_none() && ollama.get("reasoning").is_none());
    }

    #[test]
    fn an_output_cap_goes_only_on_the_capped_client_in_each_backends_field() {
        let codex = Client::new(&Choice::default())
            .unwrap()
            .with_overrides(Some("gpt-5.5".to_string()), None);
        assert!(codex.body("i", &[], &[]).get("max_output_tokens").is_none());
        let capped = codex.capped(500);
        assert_eq!(capped.body("i", &[], &[])["max_output_tokens"], 500);
        // The clone shares the guard, so the capped call is checked against the last one.
        assert!(Arc::ptr_eq(&capped.guard, &codex.guard));

        let ollama = Client::new(&Choice::default())
            .unwrap()
            .with_overrides(Some("ollama:gemma4:e2b".to_string()), None);
        assert!(
            ollama.body("i", &[], &[])["options"]
                .get("num_predict")
                .is_none()
        );
        let body = ollama.capped(500).body("i", &[], &[]);
        assert_eq!(body["options"]["num_predict"], 500);
        assert!(body.get("max_output_tokens").is_none());
    }

    #[test]
    fn a_reply_at_another_tier_turns_fast_off_once() {
        let client = Client::new(&Choice::default())
            .unwrap()
            .with_overrides(Some("gpt-5.5".to_string()), None);
        client.set_fast(true);
        let fast = client.body("i", &[], &[]);
        let plain = request_body("m", "e", "k", "i", &[], &[]);
        let tier = |t: &str| Some(t.to_string());

        assert_eq!(client.downgraded(&fast, tier(FAST_TIER)), None);
        assert_eq!(client.downgraded(&fast, None), None);
        // A call sent before fast went on asked for no tier, so its reply says nothing.
        assert_eq!(client.downgraded(&plain, tier("default")), None);
        assert!(client.fast());

        assert_eq!(client.downgraded(&fast, tier("default")), tier("default"));
        assert!(!client.fast());
        assert_eq!(client.downgraded(&fast, tier("default")), None);
    }

    #[test]
    fn ollama_has_no_fast_tier() {
        let client = Client::new(&Choice::default())
            .unwrap()
            .with_overrides(Some("ollama:gemma4:e2b".to_string()), None);
        assert!(!client.set_fast(true));
        assert!(!client.fast());
        assert!(client.body("i", &[], &[]).get("service_tier").is_none());
    }

    #[test]
    fn a_tier_change_is_no_break_to_the_guard() {
        let body = request_body("m", "e", "k", "i", &[], &[]);
        let mut guard = CacheGuard::new("c", None, true);
        guard.check(&body).unwrap();
        assert_eq!(guard.check(&with_tier(body, true)).unwrap(), None);
    }

    #[test]
    fn codex_resumes_silently_only_inside_the_cache_window() {
        let within = cache::CACHE_TTL - Duration::from_secs(1);
        let past = cache::CACHE_TTL + Duration::from_secs(1);
        assert!(Provider::Codex.resume_silently(Some(within)));
        assert!(!Provider::Codex.resume_silently(Some(past)));
        // No prior send means no warm cache to resume into, so it asks.
        assert!(!Provider::Codex.resume_silently(None));
    }

    #[test]
    fn a_cacheless_backend_always_resumes_silently() {
        assert!(Provider::Ollama.resume_silently(None));
        assert!(Provider::Ollama.resume_silently(Some(cache::CACHE_TTL * 2)));
    }

    #[test]
    fn a_child_resumes_an_offline_call_without_asking() {
        let parent = Client::new(&Choice::default()).unwrap();
        assert!(!parent.is_child);
        let child = parent.for_child(&crate::identity::Identity::default());
        // The parent already consented to the whole task, so a child never stops to ask
        // whether to resume once the network is back, cache or not.
        assert!(child.is_child);
    }

    #[test]
    fn offline_resume_is_recognised_through_the_error_chain() {
        let e = anyhow::Error::from(OfflineResume).context("resuming the turn");
        assert!(offline_resume(&e));
        assert!(!offline_resume(&anyhow!("request failed")));
    }
}
