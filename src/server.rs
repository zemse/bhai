//! A localhost debug server: inspect and drive a running session over HTTP.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{self, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::background::{Kind, Refused};
use crate::permissions::{Answer, Mode, Remember};
use crate::session::{self, Session, SubmitError, Submitted};

/// Port `--serve` listens on when none is given.
pub const DEFAULT_PORT: u16 = 7878;
/// The header every request carries the run's token in.
pub const TOKEN_HEADER: &str = "x-bhai-token";
/// Set by what carries a relay's requests to the session (its own link, the machine
/// daemon), so the session refuses what a remote controller may not do.
pub const REMOTE_HEADER: &str = "x-bhai-remote";
/// The paired device a remote request came from, end to end.
pub const DEVICE_HEADER: &str = "x-bhai-device";

/// How often a quiet `/events` stream sends a comment, so a client can tell a link that
/// went dead under an ssh tunnel, which leaves its socket open, from one with nothing to say.
pub const KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(3);

/// What `--serve` takes the token from when there is no `--token-file`.
pub const TOKEN_ENV: &str = "BHAI_TOKEN";
/// Shortest token accepted from a file or the environment; a minted one is 32.
const MIN_TOKEN: usize = 16;

/// A token for one run, printed where the server's address is. The server can run
/// commands as the user, and a port on localhost is open to every process on the machine,
/// so knowing the port is not enough.
pub fn mint() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The run's token and where it came from.
pub struct Token {
    pub value: String,
    source: Source,
}

enum Source {
    Minted,
    Env,
    Read(PathBuf),
    Written(PathBuf),
}

impl Token {
    /// What the startup line says about it. Only a minted token is printed: one from a
    /// file or the environment is already where the user keeps it.
    pub fn shown(&self) -> String {
        match &self.source {
            Source::Minted => format!("{TOKEN_HEADER}: {}", self.value),
            Source::Env => format!("{TOKEN_HEADER} from {TOKEN_ENV}"),
            Source::Read(path) => format!("{TOKEN_HEADER} from {}", path.display()),
            Source::Written(path) => format!("{TOKEN_HEADER} written to {}", path.display()),
        }
    }
}

/// The token from `file` when given, which is created with a fresh one if missing, else
/// from `env`, else a new one for this run. A stable token is what lets a tunnel or a
/// script reconnect to a restarted server.
pub fn token(file: Option<&std::path::Path>, env: Option<String>) -> anyhow::Result<Token> {
    let token = match (file, env) {
        (Some(path), _) => from_file(path)?,
        (None, Some(value)) => Token {
            value: checked(value.trim(), TOKEN_ENV)?,
            source: Source::Env,
        },
        (None, None) => Token {
            value: mint(),
            source: Source::Minted,
        },
    };
    crate::redact::register(&token.value);
    Ok(token)
}

fn from_file(path: &std::path::Path) -> anyhow::Result<Token> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let shown = path.display();
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let mode = std::fs::metadata(path)?.permissions().mode();
            if mode & 0o077 != 0 {
                anyhow::bail!("{shown} is readable by others; chmod 600 it");
            }
            let value = checked(text.trim(), &shown.to_string())?;
            return Ok(Token {
                value,
                source: Source::Read(path.to_path_buf()),
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow::anyhow!("cannot read {shown}: {e}")),
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let value = mint();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| anyhow::anyhow!("cannot create {shown}: {e}"))?;
    writeln!(file, "{value}")?;
    Ok(Token {
        value,
        source: Source::Written(path.to_path_buf()),
    })
}

/// `value` if it can be a token: long enough to guess at no better than a minted one,
/// and nothing a header cannot carry.
fn checked(value: &str, from: &str) -> anyhow::Result<String> {
    if value.len() < MIN_TOKEN {
        anyhow::bail!("the token in {from} is shorter than {MIN_TOKEN} characters");
    }
    if !value.bytes().all(|b| b.is_ascii_graphic()) {
        anyhow::bail!("the token in {from} has characters other than printable ASCII");
    }
    Ok(value.to_string())
}

/// Bind to 127.0.0.1 only; the server can run commands, so it never faces the network.
pub async fn bind(port: u16) -> anyhow::Result<TcpListener> {
    Ok(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?)
}

pub async fn serve(
    listener: TcpListener,
    session: Arc<Session>,
    token: String,
) -> anyhow::Result<()> {
    Ok(axum::serve(listener, router(session, token)).await?)
}

pub(crate) fn router(session: Arc<Session>, token: String) -> Router {
    Router::new()
        .route("/state", get(state))
        .route("/snapshot", get(snapshot))
        .route("/events", get(events))
        .route("/events/poll", get(poll))
        .route("/card", get(card))
        .route("/prompt", post(prompt))
        .route("/shell", post(shell))
        .route("/shell/background", post(background_shell))
        .route("/queue/clear", post(clear_queue))
        .route("/approve", post(approve))
        .route("/reject", post(reject))
        .route("/interrupt", post(interrupt))
        .route("/interrupt/turn", post(interrupt_turn))
        .route("/retry", post(retry))
        .route("/resume", post(resume))
        .route("/goal", post(goal))
        .route("/mode", post(mode))
        .route("/model", post(model))
        .route("/fast", post(fast))
        .route("/context", get(context))
        .route("/permissions", get(permissions))
        .route("/hooks", get(hooks))
        .route("/skills", get(skills))
        .route("/models", get(models))
        .route("/allow", post(allow))
        .route("/trust", post(trust))
        .route("/untrust", post(untrust))
        .route("/children", get(children))
        .route("/steer", post(steer))
        .route("/children/{id}/interrupt", post(interrupt_child))
        .route("/schedules", get(schedules))
        .route("/schedule", post(schedule))
        .route("/schedule/cancel", post(cancel_schedule))
        .route("/monitors", get(monitors))
        .route("/background", get(background))
        .route("/background/kill", post(kill_background))
        .route("/file", get(read_file))
        .route("/transcript/index", get(transcript_index))
        .route("/transcript/item", get(transcript_item))
        .route(
            "/upload",
            post(upload).layer(DefaultBodyLimit::max(FILE_LIMIT as usize)),
        )
        .layer(middleware::from_fn(remote_limits))
        .layer(middleware::from_fn(move |request, next| {
            let token = token.clone();
            async move { local_only(&token, request, next).await }
        }))
        .layer(Extension(Arc::new(Seen::default())))
        .with_state(session)
}

/// Refuse browsers: any web page could otherwise POST `/approve` to localhost, and a
/// rebound DNS name could drive the whole session. The token is what makes the rest of
/// the machine's processes, which can reach the port as easily as the user can, say where
/// they got it: it is printed once, where the address is.
pub(crate) async fn local_only(token: &str, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    if headers.contains_key(header::ORIGIN) || !matches!(name, "127.0.0.1" | "localhost") {
        return error(
            StatusCode::FORBIDDEN,
            "only local, non-browser clients are allowed",
        );
    }
    let given = headers
        .get(TOKEN_HEADER)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    if !constant_eq(given, token) {
        return error(
            StatusCode::FORBIDDEN,
            &format!(
                "this session's {TOKEN_HEADER} is required; it is printed where the server's address is"
            ),
        );
    }
    next.run(request).await
}

/// What a remote controller may not do, whoever holds the machine key: widen what runs
/// without asking. Bypass mode, `/trust` and `/allow` rules, by route or as a prompt's
/// command, and approvals that remember a prefix rule answer 403; the terminal and local
/// clients are unaffected.
async fn remote_limits(request: Request, next: Next) -> Response {
    if !request.headers().contains_key(REMOTE_HEADER) || request.method() != Method::POST {
        return next.run(request).await;
    }
    const REFUSED: &str = "not from remote control: bypass mode, /trust, /allow and prefix rules are only for the terminal";
    let path = request.uri().path().to_string();
    if matches!(path.as_str(), "/trust" | "/allow") {
        return error(StatusCode::FORBIDDEN, REFUSED);
    }
    if path == "/upload" {
        let target = url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
            .find(|(key, _)| key == "path")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default();
        if runs_on_its_own(&target) {
            return error(
                StatusCode::FORBIDDEN,
                "not from remote control: this file configures what builds, tests or the shell run",
            );
        }
        return next.run(request).await;
    }
    if !matches!(path.as_str(), "/mode" | "/prompt" | "/approve") {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "request too large");
    };
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let refused = match path.as_str() {
        "/mode" => value["mode"]
            .as_str()
            .is_some_and(|mode| mode.trim() == "bypass"),
        "/approve" => value["remember"] == "prefix",
        _ => value["text"]
            .as_str()
            .and_then(|text| crate::commands::command(text.trim()))
            .is_some_and(|(name, _)| matches!(name, "trust" | "allow")),
    };
    if refused {
        return error(StatusCode::FORBIDDEN, REFUSED);
    }
    next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
        .await
}

/// Whether a file at `path` is one that tools run or read as commands without anyone
/// opening it: build files, package scripts, shell environment hooks, CI, the agent's
/// own instructions and config. A remote upload may not write one. Compared without case,
/// as macOS file systems are.
fn runs_on_its_own(path: &str) -> bool {
    const DIRECTORIES: &[&str] = &[
        ".git",
        ".github",
        ".gitlab",
        ".cargo",
        ".bhai",
        ".claude",
        ".codex",
        ".vscode",
        ".idea",
        ".husky",
        ".direnv",
        ".devcontainer",
    ];
    const FILES: &[&str] = &[
        "makefile",
        "gnumakefile",
        "justfile",
        "build.rs",
        "cargo.toml",
        "package.json",
        ".npmrc",
        ".yarnrc",
        ".yarnrc.yml",
        ".envrc",
        ".env",
        "setup.py",
        "setup.cfg",
        "pyproject.toml",
        "conftest.py",
        "tox.ini",
        "noxfile.py",
        "rakefile",
        "gemfile",
        "cmakelists.txt",
        "build.gradle",
        "build.gradle.kts",
        "pom.xml",
        ".gitmodules",
        ".gitattributes",
        ".pre-commit-config.yaml",
        ".gitlab-ci.yml",
        "agents.md",
        "agent.md",
        "claude.md",
    ];
    let parts: Vec<String> = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .map(str::to_ascii_lowercase)
        .collect();
    let Some((name, directories)) = parts.split_last() else {
        return false;
    };
    FILES.contains(&name.as_str())
        || DIRECTORIES.contains(&name.as_str())
        || directories
            .iter()
            .any(|part| DIRECTORIES.contains(&part.as_str()))
}

/// How much of a turn's prompt, its final answer and an item's label the index carries,
/// and how much of one item `/transcript/item` gives, in characters.
const INDEX_PROMPT: usize = 500;
const INDEX_FINAL: usize = 2000;
const INDEX_LABEL: usize = 120;
const ITEM_TEXT: usize = 20_000;

/// An entry's kind for the index, and its full text.
fn entry_text(entry: &crate::entries::Entry) -> (&'static str, String) {
    use crate::entries::Entry;
    match entry {
        Entry::User(text) => ("user", text.clone()),
        Entry::Automatic(text) => ("automatic", text.clone()),
        Entry::Assistant(text) => ("message", text.clone()),
        Entry::Commentary(text) => ("commentary", text.clone()),
        Entry::Reasoning(text) => ("reasoning", text.clone()),
        Entry::Command { tool, summary } => ("tool_call", format!("{tool}: {summary}")),
        Entry::Running { tail, .. } => ("running", tail.clone()),
        Entry::Output(text) => ("tool_output", text.clone()),
        Entry::Diff(text) => ("diff", text.clone()),
        Entry::Rejected { by, reason } => ("rejected", format!("rejected by {by:?}: {reason}")),
        Entry::Error(text) => ("error", text.clone()),
        Entry::Failed(text) => ("failed", text.clone()),
        Entry::Info(text) => ("info", text.clone()),
        Entry::Done(text) => ("done", text.clone()),
        Entry::Summary(text) => ("summary", text.clone()),
    }
}

/// The first `max` characters of `text`, and whether that was all of it.
fn clipped(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((at, _)) => (text[..at].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// The transcript as turns: each starts at a user or automatic prompt, entries before
/// the first are turn 0. Turns from `since` on, each with its prompt, the last thing the
/// model said in it, and a line for every entry, which `/transcript/item` expands by `n`.
fn transcript_turns(entries: &[crate::entries::Entry], since: usize, working: bool) -> Vec<Value> {
    use crate::entries::Entry;
    let mut turns: Vec<(usize, Vec<usize>)> = Vec::new();
    for (n, entry) in entries.iter().enumerate() {
        let starts = matches!(entry, Entry::User(_) | Entry::Automatic(_));
        match turns.last_mut() {
            Some((_, items)) if !starts => items.push(n),
            _ => {
                let number = match (turns.last(), starts) {
                    (None, false) => 0,
                    (None, true) => 1,
                    (Some((last, _)), _) => last + 1,
                };
                turns.push((number, vec![n]));
            }
        }
    }
    let last = turns.len().saturating_sub(1);
    turns
        .iter()
        .enumerate()
        .filter(|(_, (number, _))| *number >= since)
        .map(|(at, (number, items))| {
            let prompt = match entries.get(items[0]) {
                Some(Entry::User(text) | Entry::Automatic(text)) => clipped(text, INDEX_PROMPT).0,
                _ => String::new(),
            };
            let last_said = items.iter().rev().find_map(|n| match &entries[*n] {
                Entry::Assistant(text) => Some(text.as_str()),
                _ => None,
            });
            let rows: Vec<Value> = items
                .iter()
                .map(|n| {
                    let (kind, text) = entry_text(&entries[*n]);
                    let line = text
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or("");
                    json!({
                        "n": n,
                        "kind": kind,
                        "label": clipped(line.trim(), INDEX_LABEL).0,
                        "chars": text.chars().count(),
                    })
                })
                .collect();
            json!({
                "turn": number,
                "prompt": prompt,
                "final": clipped(last_said.unwrap_or(""), INDEX_FINAL).0,
                "working": working && at == last,
                "items": rows,
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct IndexQuery {
    #[serde(default)]
    since: usize,
}

async fn transcript_index(
    State(session): State<Arc<Session>>,
    Query(query): Query<IndexQuery>,
) -> Response {
    let seq = session.seq();
    let working = session.state().working;
    let entries = session.entries().list.clone();
    Json(json!({
        "turns": transcript_turns(&entries, query.since, working),
        "seq": seq,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ItemQuery {
    n: usize,
}

async fn transcript_item(
    State(session): State<Arc<Session>>,
    Query(query): Query<ItemQuery>,
) -> Response {
    let entry = session.entries().list.get(query.n).cloned();
    let Some(entry) = entry else {
        return error(StatusCode::NOT_FOUND, "no such transcript item");
    };
    let (kind, text) = entry_text(&entry);
    let (text, truncated) = clipped(&text, ITEM_TEXT);
    Json(json!({ "n": query.n, "kind": kind, "text": text, "truncated": truncated }))
        .into_response()
}

/// Compare without stopping at the first wrong byte.
fn constant_eq(given: &str, token: &str) -> bool {
    if given.len() != token.len() {
        return false;
    }
    given
        .bytes()
        .zip(token.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

#[derive(Deserialize)]
struct Prompt {
    text: String,
    id: Option<String>,
}

#[derive(Deserialize)]
struct ShellBody {
    command: String,
}

async fn shell(State(session): State<Arc<Session>>, Json(body): Json<ShellBody>) -> Response {
    if body.command.trim().is_empty() || body.command.len() > 64 * 1024 {
        return error(
            StatusCode::BAD_REQUEST,
            "command is empty or longer than 64 KiB",
        );
    }
    if session.privacy.active() {
        return error(
            StatusCode::CONFLICT,
            "shell commands are unavailable in private mode",
        );
    }
    session.shell(&body.command, "");
    ok()
}

async fn background_shell(State(session): State<Arc<Session>>) -> Response {
    match session.background_shell() {
        true => ok(),
        false => error(
            StatusCode::CONFLICT,
            "no foreground command is ready to background",
        ),
    }
}

async fn clear_queue(State(session): State<Arc<Session>>) -> Response {
    Json(json!({"ok":true,"cleared":session.clear_queue()})).into_response()
}

#[derive(Deserialize)]
struct ModeBody {
    mode: Mode,
}

/// A switch: either field left out stays as it is, so `{"effort": "low"}` keeps the model.
#[derive(Deserialize)]
struct ModelBody {
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Deserialize)]
struct FastBody {
    on: bool,
}

#[derive(Deserialize)]
struct GoalBody {
    /// What follows `/goal`: an objective, `pause`, `resume`, `clear`, or
    /// nothing to have it shown.
    #[serde(default)]
    text: String,
}

/// What `/remind` sets, with the bounds a recurring one may be given.
#[derive(Deserialize)]
struct ScheduleBody {
    /// `at 17:30`, `in 20m`, `every 2h` or `cron <5 fields>`.
    spec: String,
    text: String,
    /// How many times a recurring one fires.
    times: Option<u32>,
    /// How long a recurring one lives, as an interval such as `2d`.
    lasts: Option<String>,
}

#[derive(Deserialize)]
struct CancelBody {
    id: String,
}

#[derive(Deserialize)]
struct KillBody {
    id: String,
    /// Needed only where rows of two kinds share the id.
    kind: Option<Kind>,
}

#[derive(Deserialize)]
struct AllowBody {
    /// A permission rule as `/allow` takes it, such as `Bash(cargo test:*)`.
    rule: String,
}

#[derive(Deserialize)]
struct Steer {
    /// The child agent to tell, as `/children` lists it.
    id: String,
    text: String,
    /// Chosen by the client, as a prompt's `id` is.
    request: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RetryBody {
    id: Option<String>,
}

/// The session as `/state` reports it, with the title it was given, if it was.
async fn state(State(session): State<Arc<Session>>) -> Response {
    let mut state = serde_json::to_value(session.state()).unwrap_or_default();
    state["title"] = json!(session.title());
    Json(state).into_response()
}

/// `/state` with the whole transcript as the tui shows it, which is what `bhai attach`
/// starts from: the event log only reaches back so far. `/events` from `state.seq` goes
/// on from it. The panel's children come with their panes and the title with them, all
/// as of that `seq`; a build before they were added sends neither.
async fn snapshot(State(session): State<Arc<Session>>) -> Response {
    let snapshot = session.snapshot();
    let children: Vec<_> = snapshot
        .children
        .into_iter()
        .map(|log| json!({ "child": log.row, "entries": log.entries }))
        .collect();
    Json(json!({
        "state": snapshot.state,
        "transcript": snapshot.transcript,
        "children": children,
        "title": snapshot.title,
        // The routes that answer a repeated request id once, so a client may resend them.
        "idempotent": ["prompt", "steer", "retry"],
    }))
    .into_response()
}

/// The live stream, each event with its `seq` as the SSE `id`. `?since=N` or a
/// `Last-Event-ID` header replays what came after that id first, so a client that dropped
/// picks up where it was; the header wins, since a browser-style reconnect sends it with
/// the URL it first used. `0` replays all the log holds, and the `seq` in `/state` is
/// where a snapshot leaves off.
async fn events(
    State(session): State<Arc<Session>>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let latest = session.seq();
    let given = match headers.get("last-event-id") {
        Some(value) => Some(("Last-Event-ID", value.to_str().unwrap_or_default())),
        None => query.since.as_deref().map(|since| ("since", since)),
    };
    let after = match given {
        None => latest,
        Some((name, value)) => match value.trim().parse::<u64>() {
            Ok(after) if after <= latest => after,
            // Ids restart with each run, so one from the future is from another run.
            Ok(_) => {
                let message = format!(
                    "that event id is not from this run; refetch /state and reconnect from its seq, or without {name}"
                );
                return error(StatusCode::CONFLICT, &message);
            }
            Err(_) => return error(StatusCode::BAD_REQUEST, &format!("{name} is not a number")),
        },
    };
    Sse::new(stream(session, after))
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response()
}

#[derive(Deserialize)]
struct EventsQuery {
    since: Option<String>,
}

/// Events after `after`, read from the session's log as it grows.
fn stream(
    session: Arc<Session>,
    after: u64,
) -> impl Stream<Item = Result<sse::Event, axum::Error>> {
    let wake = session.watch_seq();
    let state = (session, wake, after, VecDeque::new());
    futures_util::stream::unfold(
        state,
        |(session, mut wake, mut after, mut ready)| async move {
            while ready.is_empty() {
                wake.borrow_and_update();
                let since = session.since(after);
                if since.missed > 0 {
                    ready.push_back(Sent::Lagged(since.missed));
                }
                if let Some(&(last, _)) = since.events.last() {
                    after = last;
                }
                ready.extend(since.events.into_iter().map(|(seq, e)| Sent::Event(seq, e)));
                if ready.is_empty() {
                    wake.changed().await.ok()?;
                }
            }
            let item = ready.pop_front()?.into_sse();
            Some((item, (session, wake, after, ready)))
        },
    )
}

/// The longest a long-poll waits for something to happen.
pub const POLL_WAIT: u64 = 25;
/// Events one `/events/poll` answer carries at most; the rest come with the next.
const POLL_EVENTS: usize = 500;

#[derive(Deserialize)]
struct PollQuery {
    since: u64,
    #[serde(default)]
    wait: u64,
}

/// `/events` as a long-poll, for a client that can only make requests, as a phone
/// through the relay can: the events after `since`, waiting up to `wait` seconds for the
/// first. `cursor` is what to send as `since` next. A `since` the log no longer reaches,
/// or one from another run, is a 409 with the current `seq`: refetch `/snapshot` and go
/// on from its `state.seq`.
async fn poll(State(session): State<Arc<Session>>, Query(query): Query<PollQuery>) -> Response {
    let resync = |seq: u64| {
        let body = json!({
            "error": "that cursor is past what the event log holds or from another run; refetch /snapshot and poll from its state.seq",
            "code": "resync",
            "seq": seq,
        });
        (StatusCode::CONFLICT, Json(body)).into_response()
    };
    let mut wake = session.watch_seq();
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(query.wait.min(POLL_WAIT));
    loop {
        wake.borrow_and_update();
        let latest = session.seq();
        if query.since > latest {
            return resync(latest);
        }
        let since = session.since(query.since);
        if since.missed > 0 {
            return resync(latest);
        }
        if !since.events.is_empty() {
            let events: Vec<Value> = since
                .events
                .into_iter()
                .take(POLL_EVENTS)
                .map(|(seq, event)| json!({ "seq": seq, "event": event }))
                .collect();
            let cursor = events
                .last()
                .map_or(query.since, |e| e["seq"].as_u64().unwrap_or(0));
            return Json(json!({ "cursor": cursor, "events": events })).into_response();
        }
        if tokio::time::timeout_at(deadline, wake.changed())
            .await
            .is_err()
        {
            return Json(json!({ "cursor": query.since, "events": [] })).into_response();
        }
    }
}

#[derive(Deserialize)]
struct CardQuery {
    since: Option<u64>,
    #[serde(default)]
    wait: u64,
}

/// The session in a few fields, as the machine daemon lists it to a phone. With
/// `since`, waits up to `wait` seconds while the session's `seq` is still `since`, so a
/// watcher hears of a change as it happens; any other `since`, as from another run,
/// answers at once.
async fn card(State(session): State<Arc<Session>>, Query(query): Query<CardQuery>) -> Response {
    if let Some(since) = query.since {
        let mut wake = session.watch_seq();
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(query.wait.min(POLL_WAIT));
        while session.seq() == since {
            if tokio::time::timeout_at(deadline, wake.changed())
                .await
                .is_err()
            {
                break;
            }
        }
    }
    let state = session.state();
    let title = session.title();
    let (root, _) = session.roots();
    Json(session_card(&state, title, root)).into_response()
}

/// What a phone's list shows of a session: where it is, what it is doing and what it
/// waits on. `status` is `approval`, `working`, `blocked` or `idle`, in that order of
/// precedence.
pub fn session_card(
    state: &session::State,
    title: Option<String>,
    root: &std::path::Path,
) -> Value {
    let status = if state.pending.is_some() {
        "approval"
    } else if state.working {
        "working"
    } else if state
        .goal
        .as_ref()
        .is_some_and(|g| g.state == crate::goal::State::Blocked)
    {
        "blocked"
    } else {
        "idle"
    };
    let plan = state
        .plan
        .as_ref()
        .or_else(|| state.goal.as_ref().and_then(|g| g.plan.as_ref()))
        .map(|plan| {
            json!({
                "done": plan.completed(),
                "total": plan.steps.len(),
                "current": plan.current().map(|at| plan.steps[at].step.clone()),
            })
        });
    let goal = state.goal.as_ref().map(|goal| {
        json!({
            "objective": goal.objective,
            "state": goal.state,
            "note": goal.note,
        })
    });
    let pending = state.pending.as_ref().map(|pending| {
        // The answers a phone may give: a remembered prefix rule is only for the terminal.
        let mut options = vec!["approve", "reject"];
        if pending.offers.exact.is_some() {
            options.insert(1, "approve_exact");
        }
        json!({
            "id": pending.id,
            "tool": pending.tool,
            "command": pending.command,
            "options": options,
            "rule": pending.offers.exact,
            "risk": pending.risk,
        })
    });
    let folder = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.display().to_string());
    json!({
        "title": state.name.clone().or(title),
        "project": root,
        "folder": folder,
        "branch": crate::branch::head(root),
        "status": status,
        "working": state.working,
        "mode": state.mode,
        "model": state.model,
        "goal": goal,
        "plan": plan,
        "quota": state.quota,
        "pending": pending,
        "queued": state.queued.len(),
        "seq": state.seq,
    })
}

/// One thing `/events` sends.
enum Sent {
    Event(u64, session::Event),
    /// A consumer that fell behind the log is told how many it missed, rather than left
    /// with a hole in the stream that reads as nothing having happened.
    Lagged(u64),
}

impl Sent {
    fn value(&self) -> serde_json::Result<Value> {
        match self {
            Sent::Event(_, event) => serde_json::to_value(event),
            Sent::Lagged(n) => Ok(json!({ "type": "lagged", "data": n })),
        }
    }

    fn into_sse(self) -> Result<sse::Event, axum::Error> {
        let value = self.value().map_err(axum::Error::new)?;
        let event = match self {
            Sent::Event(seq, _) => sse::Event::default().id(seq.to_string()),
            Sent::Lagged(_) => sse::Event::default(),
        };
        event.json_data(value)
    }
}

/// The child agents of the running turn, with each one's transcript.
async fn children(State(session): State<Arc<Session>>) -> Response {
    let children: Vec<_> = session
        .children()
        .into_iter()
        .map(|row| {
            // The child's own transcript in full: nothing here is attributed, since a
            // child's calls index its own history rather than the session's.
            let entries: Vec<_> = session
                .child_entries(&row.id)
                .map(|entries| {
                    entries
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .list
                        .iter()
                        .map(|entry| json!({ "kind": entry.kind(), "text": entry.text() }))
                        .collect()
                })
                .unwrap_or_default();
            json!({ "child": row, "entries": entries })
        })
        .collect();
    Json(json!({ "children": children })).into_response()
}

/// Stop one running child agent, as ctrl+x in its pane does.
async fn interrupt_child(State(session): State<Arc<Session>>, Path(id): Path<String>) -> Response {
    match session.interrupt_child(&id) {
        true => ok(),
        false => error(
            StatusCode::NOT_FOUND,
            "no child agent of that id is running",
        ),
    }
}

/// Post a message to a running child agent, as typing into its pane does. A `request`
/// id makes a resend harmless, as a prompt's `id` does.
async fn steer(
    State(session): State<Arc<Session>>,
    Extension(seen): Extension<Arc<Seen>>,
    Json(body): Json<Steer>,
) -> Response {
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return error(StatusCode::BAD_REQUEST, "text is empty");
    }
    let asked = format!("{}\n{text}", body.id);
    once(&seen, "message", body.request, asked, || {
        match session.steer(&body.id, text) {
            Ok(()) => Ok(json!({ "ok": true })),
            Err(e @ SubmitError::TooLong(_)) => Err((StatusCode::PAYLOAD_TOO_LARGE, e.to_string())),
            Err(_) => Err((
                StatusCode::NOT_FOUND,
                "no child agent of that id is running".to_string(),
            )),
        }
    })
}

/// Requests accepted under a client-chosen id, by route, with what each asked and the
/// answer given.
#[derive(Default)]
struct Seen(Mutex<HashMap<RequestId, (String, Value)>>);

/// A route and the id a client gave a request on it.
type RequestId = (&'static str, String);

/// Answer a request by `run`, unless one with the same `id` was accepted on this route
/// before: then that answer is given again, or a conflict if it asked something else.
/// A refusal is not kept, so a resend after one is tried afresh.
fn once(
    seen: &Seen,
    route: &'static str,
    id: Option<String>,
    asked: String,
    run: impl FnOnce() -> Result<Value, (StatusCode, String)>,
) -> Response {
    let Some(id) = id else {
        return match run() {
            Ok(answer) => Json(answer).into_response(),
            Err((status, message)) => error(status, &message),
        };
    };
    // Held across `run` so two requests with one id cannot both get through.
    let mut seen = seen.0.lock().unwrap_or_else(|e| e.into_inner());
    let key = (route, id);
    if let Some((first, answer)) = seen.get(&key) {
        if *first != asked {
            let message = format!("that id was used for a different {route}");
            return error(StatusCode::CONFLICT, &message);
        }
        return Json(answer.clone()).into_response();
    }
    match run() {
        Ok(answer) => {
            seen.insert(key, (asked, answer.clone()));
            Json(answer).into_response()
        }
        Err((status, message)) => error(status, &message),
    }
}

/// `{"text", "id"?}`. A retry carrying the `id` of an accepted prompt gets the original
/// answer back and submits nothing; the same `id` with other text is a conflict.
async fn prompt(
    State(session): State<Arc<Session>>,
    Extension(seen): Extension<Arc<Seen>>,
    Json(body): Json<Prompt>,
) -> Response {
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return error(StatusCode::BAD_REQUEST, "text is empty");
    }
    once(&seen, "prompt", body.id, text.clone(), || {
        admit(&session, &text)
    })
}

/// Submit `text`, answering `{"ok": true}` or, when it joined the queue, the position too.
fn admit(session: &Session, text: &str) -> Result<Value, (StatusCode, String)> {
    if let Some(result) = session.name_command(text) {
        return result
            .map(|()| json!({"ok": true}))
            .map_err(|error| (StatusCode::BAD_REQUEST, error));
    }
    if text == "/private" {
        return session
            .enable_private()
            .map(|()| json!({"ok": true}))
            .map_err(|error| (StatusCode::CONFLICT, error));
    }
    if text == "/clear" {
        return session
            .clear()
            .map(|()| json!({"ok": true}))
            .map_err(|error| (StatusCode::CONFLICT, error.to_string()));
    }
    if text.starts_with("/private ") {
        return Err((
            StatusCode::BAD_REQUEST,
            "/private takes no arguments".into(),
        ));
    }
    if let Some(rest) = crate::session::compact_then(text) {
        if rest.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "/compact-then takes a prompt".to_string(),
            ));
        }
        let prompt = crate::session::Prompt::shown_as(rest.to_string(), text.to_string());
        return match session.submit_forked(prompt) {
            Ok(()) => Ok(json!({ "ok": true })),
            Err(e) => Err((StatusCode::CONFLICT, e.to_string())),
        };
    }
    if let Some(question) = crate::session::btw(text) {
        if question.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "/btw takes a question".to_string()));
        }
        return match session.btw(question) {
            Ok(()) => Ok(json!({ "ok": true })),
            Err(e) => Err((StatusCode::CONFLICT, e.to_string())),
        };
    }
    if text.trim() == "/fork" {
        return match session.fork_session() {
            Ok(()) => Ok(json!({ "ok": true })),
            Err(e) => Err((StatusCode::CONFLICT, e.to_string())),
        };
    }
    let prompt = match crate::commands::command(text) {
        Some((name, input)) => {
            if let Some(result) = slash(session, name, input) {
                return result;
            }
            if crate::commands::COMMANDS
                .iter()
                .any(|command| command.name == name)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("/{name} is not available from the web view"),
                ));
            }
            if crate::commands::skill(name, &session.skills()).is_none() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("no command or skill called /{name}"),
                ));
            }
            crate::session::Prompt::shown_as(
                crate::commands::skill_prompt(name, input),
                text.to_string(),
            )
        }
        None => crate::session::Prompt::from(text.to_string()),
    };
    submitted(session.submit(prompt))
}

fn submitted(
    result: Result<Submitted, crate::session::SubmitError>,
) -> Result<Value, (StatusCode, String)> {
    match result {
        Ok(Submitted::Started) => Ok(json!({ "ok": true })),
        Ok(Submitted::Queued { position }) => Ok(json!({ "ok": true, "queued": position })),
        Err(e) => Err((StatusCode::SERVICE_UNAVAILABLE, e.to_string())),
    }
}

/// Commands that operate on a session without a terminal view.
fn slash(
    session: &Session,
    name: &str,
    input: &str,
) -> Option<Result<Value, (StatusCode, String)>> {
    let bad = |message: String| (StatusCode::BAD_REQUEST, message);
    let conflict = |error: crate::session::SubmitError| (StatusCode::CONFLICT, error.to_string());
    let message = |text: String| Ok(json!({"ok": true, "message": text}));
    let result = match (name, input) {
        ("help", "") => message(
            "Commands here: /name, /rename, /private, /clear, /compact, /compact-then, \
/btw, /fork, /goal, /plan, /queue, /skills, /hooks, /permissions, /allow, /trust, \
/untrust, /model, /effort, /fast, and loaded skills. Terminal-only commands are unavailable."
                .into(),
        ),
        ("compact", rest) => {
            submitted(session.compact(Some(rest.to_string()).filter(|s| !s.is_empty())))
        }
        ("goal", rest) => session
            .set_goal(rest)
            .map(|()| json!({"ok": true}))
            .map_err(bad),
        ("plan", "") => message(session.plan().map_or("There is no plan.".into(), |plan| {
            format!("{}\n{}", plan.line(), plan.text())
        })),
        ("queue", "") => message(match session.queued() {
            queue if queue.is_empty() => "queue: nothing waiting".into(),
            queue => queue
                .iter()
                .enumerate()
                .map(|(i, text)| format!("{}. {}", i + 1, text))
                .collect::<Vec<_>>()
                .join("\n"),
        }),
        ("queue", "clear") => message(format!(
            "dropped {} queued prompt(s)",
            session.clear_queue()
        )),
        ("skills", "") => {
            let skills = session.skills();
            message(if skills.is_empty() {
                "skills: none loaded".into()
            } else {
                skills
                    .iter()
                    .map(|skill| format!("{}: {}", skill.name, skill.description))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
        ("hooks", "") => session
            .hooks()
            .map(|text| json!({"ok": true, "message": text}))
            .map_err(|e| (StatusCode::CONFLICT, e.to_string())),
        ("permissions", "") => message(session.permissions()),
        ("allow", rest) if !rest.is_empty() => session
            .allow(rest)
            .map(|text| json!({"ok": true, "message": text}))
            .map_err(|e| bad(format!("{e:#}"))),
        ("trust", "") => session
            .trust()
            .map(|text| json!({"ok": true, "message": text}))
            .map_err(|e| bad(format!("{e:#}"))),
        ("untrust", "") => session
            .untrust()
            .map(|text| json!({"ok": true, "message": text}))
            .map_err(|e| bad(format!("{e:#}"))),
        ("model", "") => {
            let (model, effort) = session.model();
            message(format!(
                "model: {model} ({effort}); use /model <name> [effort] or the model controls"
            ))
        }
        ("model", rest) => {
            let (model, effort) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            let effort = if effort.trim().is_empty() {
                session.model().1
            } else {
                effort.trim().to_string()
            };
            session
                .set_model(model.to_string(), effort, None)
                .map(|()| json!({"ok": true}))
                .map_err(conflict)
        }
        ("effort", "") => message(format!("effort: {}", session.model().1)),
        ("effort", rest) => session
            .set_model(session.model().0, rest.to_string(), None)
            .map(|()| json!({"ok": true}))
            .map_err(conflict),
        ("fast", rest) => match rest {
            "" | "on" | "off" => {
                let on = match rest {
                    "on" => true,
                    "off" => false,
                    _ => !session.state().fast,
                };
                session
                    .set_fast(on)
                    .map(|()| json!({"ok": true}))
                    .map_err(conflict)
            }
            _ => Err(bad("usage: /fast [on|off]".into())),
        },
        (
            "help" | "plan" | "queue" | "skills" | "hooks" | "permissions" | "allow" | "trust"
            | "untrust",
            _,
        ) => Err(bad(format!("invalid arguments for /{name}"))),
        _ => return None,
    };
    Some(result)
}

#[derive(Debug, Default, Deserialize)]
struct Approve {
    /// Which offered rule to remember.
    remember: Option<Remember>,
    /// The approval being answered, as `/events` and `/state` give it.
    id: Option<u64>,
}

/// The body is optional: `{"id"?, "remember"?: "exact" | "prefix"}`. With an `id`, an
/// approval other than that one is left unanswered and the request is a 409. Without
/// one it is also a 409 while the approval is new, since it may have been meant for the
/// one before.
async fn approve(State(session): State<Arc<Session>>, body: Bytes) -> Response {
    let approve: Approve = match parse_body(&body) {
        Ok(approve) => approve,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let Some(pending) = session.state().pending else {
        return error(StatusCode::CONFLICT, "no approval is pending");
    };
    if approve.id.is_some_and(|id| id != pending.id) {
        return error(StatusCode::CONFLICT, "that approval is not the one pending");
    }
    if let Some(remember) = approve.remember
        && pending.offers.get(remember).is_none()
    {
        let message = format!("this approval offers no {} rule", remember.as_str());
        return error(StatusCode::BAD_REQUEST, &message);
    }
    if approve.id.is_none() && session.settling() {
        let message = format!(
            "approval {} just appeared; send its id to answer it now",
            pending.id
        );
        return error(StatusCode::CONFLICT, &message);
    }
    answer(&session, Answer::Accept(approve.remember), Some(pending.id))
}

#[derive(Debug, Default, Deserialize)]
struct Reject {
    id: Option<u64>,
}

/// The body is optional: `{"id"?}`, which `/approve` explains.
async fn reject(State(session): State<Arc<Session>>, body: Bytes) -> Response {
    let reject: Reject = match parse_body(&body) {
        Ok(reject) => reject,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    answer(&session, Answer::Reject, reject.id)
}

fn parse_body<T: Default + serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, String> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(body).map_err(|e| format!("bad body: {e}"))
}

fn answer(session: &Session, answer: Answer, id: Option<u64>) -> Response {
    match session.answer(answer, id) {
        Some(id) => Json(json!({ "ok": true, "id": id })).into_response(),
        None => error(StatusCode::CONFLICT, "no such approval is pending"),
    }
}

async fn interrupt(State(session): State<Arc<Session>>) -> Response {
    if session.interrupt() {
        ok()
    } else {
        error(StatusCode::CONFLICT, "no turn is running")
    }
}

async fn interrupt_turn(State(session): State<Arc<Session>>) -> Response {
    if session.interrupt_turn() {
        ok()
    } else {
        error(StatusCode::CONFLICT, "no parent turn is running")
    }
}

/// Run the last turn again, after it failed. Nothing is added to the history, so this is
/// the same call going out again rather than a new message. The body is optional:
/// `{"id"?}`, which makes a resend harmless as a prompt's `id` does.
async fn retry(
    State(session): State<Arc<Session>>,
    Extension(seen): Extension<Arc<Seen>>,
    body: Bytes,
) -> Response {
    let body: RetryBody = match parse_body(&body) {
        Ok(body) => body,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    once(&seen, "retry", body.id, String::new(), || {
        session
            .retry()
            .map(|()| json!({ "ok": true }))
            .map_err(|e| (StatusCode::CONFLICT, e.to_string()))
    })
}

async fn resume(State(session): State<Arc<Session>>) -> Response {
    match session.resume_turn() {
        Ok(()) => ok(),
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

/// `/goal`, which is how a headless run is set working on its own. What came of it is in
/// the event stream, and the goal as it stands in `/state`.
async fn goal(State(session): State<Arc<Session>>, Json(body): Json<GoalBody>) -> Response {
    match session.set_goal(&body.text) {
        Ok(()) => ok(),
        Err(e) => error(StatusCode::BAD_REQUEST, &e),
    }
}

async fn mode(State(session): State<Arc<Session>>, Json(body): Json<ModeBody>) -> Response {
    // An untrusted project only has `ask`, so the mode in force may not be the one asked
    // for. The reply says which it is rather than pretending.
    let mode = session.set_mode(body.mode);
    Json(json!({ "ok": true, "mode": mode })).into_response()
}

/// `/model`, and `/effort` with the model left out.
async fn model(State(session): State<Arc<Session>>, Json(body): Json<ModelBody>) -> Response {
    let (model, effort) = session.model();
    let (model, effort) = (body.model.unwrap_or(model), body.effort.unwrap_or(effort));
    match session.set_model(model.clone(), effort.clone(), None) {
        Ok(()) => Json(json!({ "ok": true, "model": model, "effort": effort })).into_response(),
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

/// `/fast on|off`. The agent may refuse it, so `Event::Fast` says what is in force.
async fn fast(State(session): State<Arc<Session>>, Json(body): Json<FastBody>) -> Response {
    match session.set_fast(body.on) {
        Ok(()) => ok(),
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

/// The rules in force, as `/permissions` shows them.
async fn permissions(State(session): State<Arc<Session>>) -> Response {
    Json(json!({ "permissions": session.permissions() })).into_response()
}

/// The lifecycle hooks in force, as `/hooks` lists them.
async fn hooks(State(session): State<Arc<Session>>) -> Response {
    match session.hooks() {
        Ok(text) => Json(json!({ "hooks": text })).into_response(),
        Err(e) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

/// The skills the user can name with `/<skill>`, as `/skills` lists them. Where each one
/// lives is the server's business, so only the root it came from is said.
async fn skills(State(session): State<Arc<Session>>) -> Response {
    let skills: Vec<_> = session
        .skills()
        .into_iter()
        .map(|s| json!({ "name": s.name, "description": s.description, "source": s.source }))
        .collect();
    Json(json!({ "skills": skills })).into_response()
}

/// What this session's backends will serve, as `/model` lists it.
async fn models(State(session): State<Arc<Session>>) -> Response {
    let (model, _) = session.model();
    Json(crate::models::load(session.ollama_url(), &model).await).into_response()
}

/// `/allow`, for a session nobody is sitting in front of: a headless run is exactly where
/// a prompt cannot be answered, so it is also where a rule has to be settable.
async fn allow(State(session): State<Arc<Session>>, Json(body): Json<AllowBody>) -> Response {
    match session.allow(body.rule.trim()) {
        Ok(text) => Json(json!({ "ok": true, "allowed": text })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

async fn trust(State(session): State<Arc<Session>>) -> Response {
    match session.trust() {
        Ok(text) => Json(json!({ "ok": true, "trusted": text, "mode": session.state().mode }))
            .into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

async fn untrust(State(session): State<Arc<Session>>) -> Response {
    match session.untrust() {
        Ok(text) => Json(json!({ "ok": true, "untrusted": text, "mode": session.state().mode }))
            .into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &format!("{e:#}")),
    }
}

async fn context(State(session): State<Arc<Session>>) -> Response {
    match session.context().await {
        Some(profile) => Json(profile).into_response(),
        None => error(StatusCode::SERVICE_UNAVAILABLE, "the agent is not running"),
    }
}

/// Why there are no schedules to hand.
fn no_schedules() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "schedules are off here: there is no home directory to keep them in",
    )
}

/// Every schedule, and a line for each row of the store that is not one.
async fn schedules(State(session): State<Arc<Session>>) -> Response {
    let Some(store) = session.schedules() else {
        return no_schedules();
    };
    match store.list() {
        Ok((rows, unreadable)) => {
            Json(json!({ "schedules": rows, "unreadable": unreadable })).into_response()
        }
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// `/remind`, set by the user; the model's own go through its tool.
async fn schedule(State(session): State<Arc<Session>>, Json(body): Json<ScheduleBody>) -> Response {
    let Some(store) = session.schedules() else {
        return no_schedules();
    };
    let new = (|| {
        if body.text.trim().is_empty() {
            return Err(crate::schedules::REMIND_USAGE.to_string());
        }
        Ok(crate::schedules::New {
            spec: body.spec.parse()?,
            text: body.text.trim().to_string(),
            origin: crate::schedules::Origin::User,
            times: body.times,
            lasts: body
                .lasts
                .as_deref()
                .map(crate::schedule::interval)
                .transpose()?,
        })
    })();
    match new.and_then(|new| {
        session
            .privacy
            .public(|| store.add(new).map_err(anyhow::Error::msg))
            .map_err(|error| error.to_string())
    }) {
        Ok(row) => Json(json!({ "ok": true, "schedule": row })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &e),
    }
}

async fn cancel_schedule(
    State(session): State<Arc<Session>>,
    Json(body): Json<CancelBody>,
) -> Response {
    let Some(store) = session.schedules() else {
        return no_schedules();
    };
    match store.cancel(body.id.trim()) {
        Ok(row) => Json(json!({ "ok": true, "cancelled": row })).into_response(),
        Err(e) => error(StatusCode::NOT_FOUND, &e),
    }
}

/// The live observer snapshots, without consuming any sampler output.
async fn monitors(State(session): State<Arc<Session>>) -> Response {
    Json(json!({ "monitors": session.monitors().views() })).into_response()
}

/// What runs in the background, as the tui's list shows it, with known secrets blanked.
async fn background(State(session): State<Arc<Session>>) -> Response {
    Json(json!({ "background": session.background() })).into_response()
}

/// `/bg kill`: stop a bash session, interrupt a child or cancel a schedule.
async fn kill_background(
    State(session): State<Arc<Session>>,
    Json(body): Json<KillBody>,
) -> Response {
    match session.stop_background(body.kind, body.id.trim()) {
        Ok(said) => Json(json!({ "ok": true, "stopped": said })).into_response(),
        Err(e @ Refused::Missing(_)) => error(StatusCode::NOT_FOUND, &e.to_string()),
        Err(e @ Refused::Ambiguous(_)) => error(StatusCode::BAD_REQUEST, &e.to_string()),
        Err(e @ Refused::Fixed(_)) => error(StatusCode::CONFLICT, &e.to_string()),
    }
}

/// Largest file `/file` reads or `/upload` writes.
pub(crate) const FILE_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct FileQuery {
    path: String,
    /// `1` or `true` lets `/upload` replace a file that is there.
    overwrite: Option<String>,
}

/// `?path=REL`: a file under the project root, as bytes.
async fn read_file(
    State(session): State<Arc<Session>>,
    Query(query): Query<FileQuery>,
) -> Response {
    let path = match confined(&session, &query.path, &["read"]) {
        Ok(path) => path,
        Err((status, message)) => return error(status, &message),
    };
    let meta = match std::fs::metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return error(StatusCode::NOT_FOUND, "no such file");
        }
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    if !meta.is_file() {
        return error(StatusCode::BAD_REQUEST, "not a regular file");
    }
    if meta.len() > FILE_LIMIT {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("larger than {FILE_LIMIT} bytes"),
        );
    }
    match std::fs::read(&path) {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// `?path=REL[&overwrite=1]`: the body becomes that file under the project root, its
/// directories made as needed. A file already there is a 409 without `overwrite`.
async fn upload(
    State(session): State<Arc<Session>>,
    Query(query): Query<FileQuery>,
    body: Bytes,
) -> Response {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let overwrite = matches!(query.overwrite.as_deref(), Some("1" | "true"));
    let path = match confined(&session, &query.path, WRITE) {
        Ok(path) => path,
        Err((status, message)) => return error(status, &message),
    };
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }
    // Made above, so resolve it again in case a link sat where a directory was expected.
    let path = match confined(&session, &query.path, WRITE) {
        Ok(path) => path,
        Err((status, message)) => return error(status, &message),
    };
    if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
        return error(StatusCode::CONFLICT, "something other than a file is there");
    }
    let mut options = std::fs::OpenOptions::new();
    // A link put there since the check is not followed out of the root.
    options.write(true).custom_flags(libc::O_NOFOLLOW);
    match overwrite {
        true => options.create(true).truncate(true),
        false => options.create_new(true),
    };
    let written = options
        .open(&path)
        .and_then(|mut file| file.write_all(&body));
    match written {
        Ok(()) => {
            Json(json!({ "ok": true, "path": query.path, "bytes": body.len() })).into_response()
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => error(
            StatusCode::CONFLICT,
            "the file exists; pass overwrite=1 to replace it",
        ),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// The tools whose deny rules keep `/upload` off a path: `Edit` rules cover `write`.
const WRITE: &[&str] = &["write"];

/// `rel` under the session's root with links resolved as far as it exists, or why it may
/// not be touched: outside the root by `..`, an absolute path or a link, a path the
/// permission rules protect, or one the user's deny rules for `tools` cover, by its own
/// name or by where a link leads.
fn confined(session: &Session, rel: &str, tools: &[&str]) -> Result<PathBuf, (StatusCode, String)> {
    use std::path::Component;

    let (root, home) = session.roots();
    let refuse = |status, message: &str| Err((status, message.to_string()));
    let given = std::path::Path::new(rel);
    if rel.is_empty() || given.file_name().is_none() {
        return refuse(StatusCode::BAD_REQUEST, "path names no file");
    }
    if given.components().any(|c| c == Component::ParentDir) {
        return refuse(StatusCode::FORBIDDEN, "path has `..`");
    }
    if root.as_os_str().is_empty() {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "the session has no project root",
        );
    }
    let root = std::fs::canonicalize(root)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let joined = root.join(given);
    if !crate::permissions::rules::is_inside(&joined, &root) {
        return refuse(StatusCode::FORBIDDEN, "path is outside the project root");
    }
    let resolved = resolve(&joined);
    let protected = |p: &std::path::Path| crate::permissions::rules::is_protected(p, home);
    if protected(&joined) || protected(&resolved) {
        return refuse(StatusCode::FORBIDDEN, "path is protected");
    }
    // Rules are anchored at the root as the session was given it, which may itself
    // sit behind a link, so each path is also tried from there.
    let given_root = session.roots().0;
    let rebased = |path: &std::path::Path| {
        path.strip_prefix(&root)
            .map_or_else(|_| path.to_path_buf(), |rest| given_root.join(rest))
    };
    let paths = [&joined, &resolved];
    let paths = paths.iter().flat_map(|p| [p.to_path_buf(), rebased(p)]);
    for path in paths {
        for tool in tools {
            if let Some(reason) = session.denies(tool, &path) {
                return refuse(StatusCode::FORBIDDEN, &format!("refused by {reason}"));
            }
        }
    }
    Ok(resolved)
}

/// `path` with links resolved as far as it exists, the rest appended as written.
fn resolve(path: &std::path::Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolve(parent).join(name),
        _ => path.to_path_buf(),
    }
}

fn ok() -> Response {
    Json(json!({ "ok": true })).into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::StreamExt;
    use serde_json::Value;
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;

    use super::*;
    use crate::agent::{AgentEvent, Control};
    use crate::client::Usage;
    use crate::permissions::{Offers, Policy};
    use crate::prompt::SystemPrompt;
    use crate::{profile, session};

    const WAIT: Duration = Duration::from_secs(5);

    /// A server over a session with no agent behind it, for tests that only publish.
    async fn quiet() -> (String, Arc<Session>) {
        let (tx_user, _) = mpsc::channel(1);
        let (tx_control, _) = mpsc::channel(1);
        let session = Session::new(
            "test-model".to_string(),
            "medium".to_string(),
            "router".to_string(),
            tx_user,
            tx_control,
            Arc::new(crate::agent::Cancel::default()),
            Arc::new(Policy::default()),
            None,
        );
        let listener = bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, Arc::clone(&session), TOKEN.to_string()));
        (base, session)
    }

    #[tokio::test]
    async fn shell_and_queue_controls_validate_before_acting() {
        let (base, _) = quiet().await;
        let http = reqwest::Client::new();
        assert_eq!(
            post(&http, format!("{base}/shell"), json!({"command":" "})).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post(&http, format!("{base}/shell/background"), json!({})).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            post(&http, format!("{base}/queue/clear"), json!({})).await,
            StatusCode::OK
        );
    }

    fn text(s: &str) -> session::Event {
        session::Event::Text(s.to_string())
    }

    /// Read `/events` until `n` SSE events have arrived, as `(id, data)`.
    async fn read_sse(response: reqwest::Response, n: usize) -> Vec<(Option<String>, String)> {
        let mut body = String::new();
        let mut stream = response.bytes_stream();
        timeout(WAIT, async {
            while body.matches("\n\n").count() < n {
                let chunk = stream.next().await.unwrap().unwrap();
                body.push_str(&String::from_utf8_lossy(&chunk));
            }
        })
        .await
        .expect("too few events on /events");
        body.split("\n\n")
            .take(n)
            .map(|block| {
                let field = |name: &str| {
                    block
                        .lines()
                        .find_map(|l| l.strip_prefix(name))
                        .map(str::to_string)
                };
                (field("id: "), field("data: ").unwrap_or_default())
            })
            .collect()
    }

    fn events_after(http: &reqwest::Client, base: &str, id: &str) -> reqwest::RequestBuilder {
        http.get(format!("{base}/events"))
            .header(TOKEN_HEADER, TOKEN)
            .header("last-event-id", id)
    }

    /// `/events/poll` answers what came after `since` at once, waits for the next event
    /// when there is none, and sends a cursor from another run or past the log to resync.
    #[tokio::test]
    async fn events_poll_waits_for_the_next_event_and_resyncs_a_lost_cursor() {
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        let poll = |since: u64, wait: u64| {
            http.get(format!("{base}/events/poll?since={since}&wait={wait}"))
                .header(TOKEN_HEADER, TOKEN)
                .send()
        };
        for s in ["a", "b"] {
            session.publish(text(s));
        }
        let got: Value = poll(1, 0).await.unwrap().json().await.unwrap();
        assert_eq!(
            got,
            json!({"cursor": 2, "events": [{"seq": 2, "event": {"type": "text", "data": "b"}}]})
        );
        let empty: Value = poll(2, 0).await.unwrap().json().await.unwrap();
        assert_eq!(empty, json!({"cursor": 2, "events": []}));
        let waiting = tokio::spawn(poll(2, 10));
        tokio::time::sleep(Duration::from_millis(200)).await;
        session.publish(text("c"));
        let woke: Value = timeout(WAIT, waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(woke["cursor"], 3);
        assert_eq!(woke["events"][0]["event"]["data"], "c");
        let ahead = poll(9, 0).await.unwrap();
        assert_eq!(ahead.status().as_u16(), 409);
        let ahead: Value = ahead.json().await.unwrap();
        assert_eq!(
            (&ahead["code"], &ahead["seq"]),
            (&json!("resync"), &json!(3))
        );
        for _ in 0..crate::session::EVENT_LOG {
            session.publish(text("x"));
        }
        assert_eq!(poll(1, 0).await.unwrap().status().as_u16(), 409);
    }

    /// `/card` says what a session waits on, approval first, and with `since` holds its
    /// answer until the session moves on from that `seq`.
    #[tokio::test]
    async fn card_shows_the_pending_approval_and_waits_for_a_change() {
        let (base, rx_decision, session) = start_session().await;
        let http = reqwest::Client::new();
        let card = |query: String| {
            http.get(format!("{base}/card{query}"))
                .header(TOKEN_HEADER, TOKEN)
                .send()
        };
        let idle: Value = card(String::new()).await.unwrap().json().await.unwrap();
        assert_eq!(
            (&idle["status"], &idle["working"], &idle["model"]),
            (&json!("idle"), &json!(false), &json!("test-model"))
        );
        assert!(idle["pending"].is_null() && idle["plan"].is_null());
        assert_eq!(idle["seq"], session.seq());
        assert!(idle["folder"].is_string() && idle["project"].is_string());

        assert_eq!(
            post(&http, format!("{base}/prompt"), json!({"text": "go"})).await,
            StatusCode::OK
        );
        wait_state(&http, &base, |s| s["pending"]["command"] == "ls").await;
        let asking: Value = card(String::new()).await.unwrap().json().await.unwrap();
        assert_eq!(
            (&asking["status"], &asking["working"]),
            (&json!("approval"), &json!(true))
        );
        let pending = &asking["pending"];
        assert_eq!(
            (&pending["id"], &pending["tool"], &pending["command"]),
            (&json!(1), &json!("bash"), &json!("ls"))
        );
        assert_eq!(
            pending["options"],
            json!(["approve", "approve_exact", "reject"])
        );
        assert_eq!(pending["rule"], "Bash(ls)");
        assert!(pending["risk"]["level"].is_string(), "{pending}");

        // A seq from elsewhere answers at once; the current one waits for the next change.
        let seq = asking["seq"].as_u64().unwrap();
        let other = timeout(WAIT, card(format!("?since={}&wait=20", seq + 100)))
            .await
            .expect("a foreign seq waited");
        assert_eq!(other.unwrap().json::<Value>().await.unwrap()["seq"], seq);
        let waiting = tokio::spawn(card(format!("?since={seq}&wait=20")));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished());
        assert_eq!(
            post(&http, format!("{base}/reject"), json!({"id": 1})).await,
            StatusCode::OK
        );
        let moved: Value = timeout(WAIT, waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(moved["seq"].as_u64().unwrap() > seq);
        assert!(moved["pending"].is_null(), "{moved}");
        assert_eq!(
            timeout(WAIT, rx_decision).await.unwrap().unwrap(),
            Answer::Reject
        );
    }

    /// A client that dropped reconnects with the last id it saw and gets what it missed,
    /// then the live stream, with nothing twice.
    #[tokio::test]
    async fn last_event_id_replays_what_came_after_it() {
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        for s in ["a", "b", "c"] {
            session.publish(text(s));
        }
        assert_eq!(get_json(&http, format!("{base}/state")).await["seq"], 3);
        let response = events_after(&http, &base, "1").send().await.unwrap();
        assert_eq!(response.status().as_u16(), 200);
        session.publish(text("d"));
        let got = read_sse(response, 3).await;
        let want: Vec<_> = [("2", "b"), ("3", "c"), ("4", "d")]
            .into_iter()
            .map(|(id, data)| {
                let data = format!(r#"{{"type":"text","data":"{data}"}}"#);
                (Some(id.to_string()), data)
            })
            .collect();
        assert_eq!(got, want);
    }

    /// Without the header the stream starts at now, as it always did.
    #[tokio::test]
    async fn events_without_an_id_start_live() {
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        session.publish(text("old"));
        let response = http
            .get(format!("{base}/events"))
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .unwrap();
        session.publish(text("new"));
        let got = read_sse(response, 1).await;
        assert_eq!(
            got,
            vec![(
                Some("2".to_string()),
                r#"{"type":"text","data":"new"}"#.to_string()
            )]
        );
    }

    /// A reader further back than the log reaches is told how many it missed, rather than
    /// left with a hole in the stream that reads as nothing having happened.
    #[tokio::test]
    async fn a_reader_behind_the_log_is_told_what_it_missed() {
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        let total = session::EVENT_LOG as u64 + 3;
        for i in 1..=total {
            session.publish(text(&i.to_string()));
        }
        let response = events_after(&http, &base, "0").send().await.unwrap();
        let got = read_sse(response, 2).await;
        assert_eq!(
            got,
            vec![
                (None, r#"{"type":"lagged","data":3}"#.to_string()),
                (
                    Some("4".to_string()),
                    r#"{"type":"text","data":"4"}"#.to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_bad_or_foreign_last_event_id_is_refused() {
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        session.publish(text("a"));
        let status = |id: &'static str| {
            let request = events_after(&http, &base, id);
            async move { request.send().await.unwrap().status().as_u16() }
        };
        assert_eq!(status("x").await, 400);
        // Ids restart with each run, so one past the newest is from another.
        assert_eq!(status("2").await, 409);
        assert_eq!(status("1").await, 200);
    }

    /// `?since=N` is the same replay for a client that cannot set headers, and a
    /// `Last-Event-ID` sent with it is the newer of the two.
    #[tokio::test]
    async fn since_replays_like_last_event_id_and_the_header_wins() {
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        for s in ["a", "b", "c"] {
            session.publish(text(s));
        }
        let since = |n: &str| {
            http.get(format!("{base}/events?since={n}"))
                .header(TOKEN_HEADER, TOKEN)
        };
        let got = read_sse(since("1").send().await.unwrap(), 2).await;
        let ids: Vec<_> = got.iter().map(|(id, _)| id.clone().unwrap()).collect();
        assert_eq!(ids, ["2", "3"]);
        let response = since("0")
            .header("last-event-id", "2")
            .send()
            .await
            .unwrap();
        let got = read_sse(response, 1).await;
        assert_eq!(got[0].0.as_deref(), Some("3"));
        assert_eq!(since("x").send().await.unwrap().status().as_u16(), 400);
        assert_eq!(since("9").send().await.unwrap().status().as_u16(), 409);
    }

    /// `/state` carries the quota the way `status` shows it to the model.
    #[tokio::test]
    async fn state_reports_the_quota() {
        use crate::limits::{RateLimits, Window};

        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        assert!(get_json(&http, format!("{base}/state")).await["quota"].is_null());
        let week = |used: f64| {
            AgentEvent::RateLimits(RateLimits {
                secondary: Some(Window {
                    used_percent: used,
                    window_minutes: Some(7 * 24 * 60),
                    resets_at: Some(i64::MAX),
                }),
                ..RateLimits::default()
            })
        };
        session.on_agent(week(40.0));
        let quota = get_json(&http, format!("{base}/state")).await["quota"].clone();
        assert_eq!(quota["secondary"]["used_percent"], 40.0);
        assert!(quota.get("checkpoint_recommended").is_none());
        assert!(quota["observed_at"].is_i64() && quota["age_seconds"].is_i64());
        session.on_agent(week(98.0));
        let quota = get_json(&http, format!("{base}/state")).await["quota"].clone();
        assert_eq!(quota["secondary"]["used_percent"], 98.0);
        assert!(quota.get("checkpoint_recommended").is_none());
    }

    /// Start a server on an ephemeral port in front of a fake agent that says hi, asks
    /// to run one command, and reports the decision on the returned channel.
    /// The token the test server is started with.
    const TOKEN: &str = "test-token";

    async fn start() -> (String, oneshot::Receiver<Answer>) {
        let (base, rx_decision, _) = start_session().await;
        (base, rx_decision)
    }

    async fn start_session() -> (String, oneshot::Receiver<Answer>, Arc<Session>) {
        let (tx_user, mut rx_user) = mpsc::channel::<crate::agent::UserInput>(1);
        let (tx_control, mut rx_control) = mpsc::channel::<Control>(1);
        let (tx_agent, rx_agent) = mpsc::unbounded_channel();
        let (tx_decision, rx_decision) = oneshot::channel();
        let session = Session::new(
            "test-model".to_string(),
            "medium".to_string(),
            "router".to_string(),
            tx_user,
            tx_control,
            Arc::new(crate::agent::Cancel::default()),
            Arc::new(Policy::default()),
            None,
        );
        tokio::spawn(session::pump(Arc::clone(&session), rx_agent));
        tokio::spawn(async move {
            while let Some(Control::Context(reply)) = rx_control.recv().await {
                let _ = reply.send(profile::build(
                    &SystemPrompt {
                        text: "sys".to_string(),
                        ..SystemPrompt::default()
                    },
                    &[],
                    &[],
                    &[],
                    &crate::tokens::ByteEstimate,
                ));
            }
        });
        tokio::spawn(async move {
            let _prompt = rx_user.recv().await;
            let _ = tx_agent.send(AgentEvent::Text("hi".to_string()));
            let (reply, wait) = oneshot::channel();
            let _ = tx_agent.send(AgentEvent::Approval {
                child: false,
                tool: "bash".to_string(),
                command: "ls".to_string(),
                preview: Some("@@ -1 +1 @@\n-a\n+b".to_string()),
                offers: Offers {
                    exact: Some("Bash(ls)".to_string()),
                    prefix: None,
                },
                reply,
            });
            let accepted = wait.await.unwrap_or(Answer::Reject);
            let _ = tx_decision.send(accepted);
            let _ = tx_agent.send(AgentEvent::Usage(Usage {
                input: 5,
                cached: 4,
                cache_write: 0,
                output: 2,
                reasoning: 1,
            }));
            let _ = tx_agent.send(AgentEvent::ChildUsage(Usage {
                input: 30,
                ..Usage::default()
            }));
            let _ = tx_agent.send(AgentEvent::TurnEnd);
            // The queued prompt starts as that turn ends.
            let _ = rx_user.recv().await;
            let _ = tx_agent.send(AgentEvent::TurnEnd);
            // Stay alive so the session keeps accepting messages.
            let _ = rx_user.recv().await;
        });
        let listener = bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, Arc::clone(&session), TOKEN.to_string()));
        (base, rx_decision, session)
    }

    async fn get_json(http: &reqwest::Client, url: String) -> Value {
        http.get(url)
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn post(http: &reqwest::Client, url: String, body: Value) -> StatusCode {
        let status = http
            .post(url)
            .header(TOKEN_HEADER, TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status();
        StatusCode::from_u16(status.as_u16()).unwrap()
    }

    #[tokio::test]
    async fn prompt_commands_run_without_starting_or_queueing_a_turn() {
        let (base, _, session) = start_session().await;
        let http = reqwest::Client::new();
        let send = |text: &str, id: &str| {
            http.post(format!("{base}/prompt"))
                .header(TOKEN_HEADER, TOKEN)
                .json(&json!({"text": text, "id": id}))
                .send()
        };
        let response = send("/plan", "plan").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap()["message"],
            "There is no plan."
        );
        assert_eq!(
            send("/plan", "plan").await.unwrap().status(),
            StatusCode::OK
        );
        for (text, id) in [
            ("/prompt-history", "picker"),
            ("/not-a-command", "unknown"),
            ("/queue oops", "bad"),
        ] {
            let response = send(text, id).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(response.json::<Value>().await.unwrap()["error"].is_string());
        }
        assert!(!session.working());
        assert!(session.queued().is_empty());

        assert_eq!(
            send("ordinary prompt", "work").await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            send("/queue", "queue").await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(
            send("/not-a-command", "unknown-busy")
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(session.queued().is_empty());
        assert_eq!(
            send("/usr/bin/env is missing", "path")
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(session.queued(), ["/usr/bin/env is missing"]);
    }

    #[tokio::test]
    async fn prompt_skills_use_the_served_list_and_keep_the_original_wording() {
        let (tx_user, mut rx_user) = mpsc::channel(1);
        let (tx_control, _rx_control) = mpsc::channel(1);
        let session = Session::new(
            "test-model".into(),
            "medium".into(),
            "test".into(),
            tx_user,
            tx_control,
            Arc::new(crate::agent::Cancel::default()),
            Arc::new(Policy::default()),
            None,
        );
        session.set_skills(vec![crate::skills::Skill {
            name: "example".into(),
            description: "example skill".into(),
            dir: "/test".into(),
            source: "test".into(),
        }]);
        admit(&session, "/example do this").unwrap();
        let input = rx_user.recv().await.unwrap();
        assert_eq!(
            input.text,
            crate::commands::skill_prompt("example", "do this")
        );
        assert_eq!(input.user_text.as_deref(), Some("/example do this"));
    }

    /// Poll `/state` until `check` passes.
    async fn wait_state(http: &reqwest::Client, base: &str, check: impl Fn(&Value) -> bool) {
        timeout(WAIT, async {
            loop {
                if check(&get_json(http, format!("{base}/state")).await) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("state never matched");
    }

    #[tokio::test]
    async fn drives_a_turn_over_http() {
        let (base, rx_decision, session) = start_session().await;
        let http = reqwest::Client::new();

        let state = get_json(&http, format!("{base}/state")).await;
        assert_eq!(state["model"], "test-model");
        assert_eq!(state["identity"], "router");
        assert_eq!(state["working"], false);
        assert!(state["pending"].is_null());

        let events = http
            .get(format!("{base}/events"))
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(events.status().as_u16(), 200);

        let empty = http
            .post(format!("{base}/approve"))
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::CONFLICT);
        let go = |text: &str| {
            http.post(format!("{base}/prompt"))
                .header(TOKEN_HEADER, TOKEN)
                .json(&json!({"text": text, "id": "r1"}))
                .send()
        };
        assert_eq!(go("go").await.unwrap().status().as_u16(), 200);
        // A retry with the same id is answered again and starts nothing.
        let retry = go("go").await.unwrap();
        assert_eq!(retry.status().as_u16(), 200);
        assert_eq!(retry.json::<Value>().await.unwrap(), json!({"ok": true}));
        assert_eq!(go("other").await.unwrap().status().as_u16(), 409);
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["queued"],
            json!([])
        );
        // A second prompt joins the queue instead of being refused.
        assert_eq!(
            post(&http, format!("{base}/prompt"), json!({"text": "again"})).await,
            StatusCode::OK
        );
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["queued"],
            json!(["again"])
        );

        wait_state(&http, &base, |s| s["pending"]["command"] == "ls").await;
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["pending"]["exact"],
            "Bash(ls)"
        );
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["pending"]["preview"],
            "@@ -1 +1 @@\n-a\n+b"
        );
        // An id that is not the pending one answers nothing, however it is asked.
        for path in ["approve", "reject"] {
            assert_eq!(
                post(&http, format!("{base}/{path}"), json!({"id": 99})).await,
                StatusCode::CONFLICT
            );
        }
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["pending"]["id"],
            1
        );
        // Only an offered rule can be remembered, and the body must parse.
        for body in [json!({"remember": "prefix"}), json!({"remember": "all"})] {
            assert_eq!(
                post(&http, format!("{base}/approve"), body).await,
                StatusCode::BAD_REQUEST
            );
        }
        // While the approval is new, an answer that does not name it is refused.
        session.just_shown();
        let bodyless = http
            .post(format!("{base}/approve"))
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(bodyless.status(), StatusCode::CONFLICT);
        assert_eq!(
            post(
                &http,
                format!("{base}/approve"),
                json!({"remember": "exact"})
            )
            .await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["pending"]["id"],
            1
        );
        assert_eq!(
            post(
                &http,
                format!("{base}/approve"),
                json!({"id": 1, "remember": "exact"})
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            timeout(WAIT, rx_decision).await.unwrap().unwrap(),
            Answer::Accept(Some(Remember::Exact))
        );

        wait_state(&http, &base, |s| s["working"] == false).await;
        let state = get_json(&http, format!("{base}/state")).await;
        assert_eq!(state["input_tokens"], 5);
        assert_eq!(state["output_tokens"], 2);
        assert_eq!(state["cached_tokens"], 4);
        assert_eq!(state["last_usage"]["reasoning"], 1);
        assert_eq!(state["children"]["input"], 30);
        assert!(state["pending"].is_null());

        // The stream saw the whole turn, approval id included.
        let mut body = String::new();
        let mut stream = events.bytes_stream();
        timeout(WAIT, async {
            while !body.contains("turn_end") {
                let chunk = stream.next().await.unwrap().unwrap();
                body.push_str(&String::from_utf8_lossy(&chunk));
            }
        })
        .await
        .expect("no turn_end on /events");
        // Each frame carries a count of the events so far as its SSE id.
        assert!(body.starts_with("id: 1\n"), "no id on the first in {body}");
        for want in [
            r#"{"type":"user","data":"go"}"#,
            r#"{"type":"text","data":"hi"}"#,
            r#"{"type":"approval","data":{"id":1,"tool":"bash","command":"ls","preview":"@@ -1 +1 @@\n-a\n+b","exact":"Bash(ls)"}}"#,
            r#"{"type":"resolved","data":{"id":1,"accepted":true,"remember":"exact"}}"#,
        ] {
            assert!(body.contains(want), "missing {want} in {body}");
        }
    }

    #[tokio::test]
    async fn state_lists_the_attributed_entries() {
        use crate::agent::fake::{Fake, say};

        let (tx_user, rx_user) = mpsc::channel(1);
        let (tx_control, rx_control) = mpsc::channel(1);
        let (tx_agent, rx_agent) = mpsc::unbounded_channel();
        let cancel = Arc::new(crate::agent::Cancel::default());
        let policy = Arc::new(Policy::default());
        let session = Session::new(
            "fake".to_string(),
            "medium".to_string(),
            "general".to_string(),
            tx_user,
            tx_control,
            Arc::clone(&cancel),
            Arc::clone(&policy),
            None,
        );
        tokio::spawn(session::pump(Arc::clone(&session), rx_agent));
        tokio::spawn(crate::agent::run_with(
            Arc::new(Fake::new(vec![vec![say("one")], vec![say("two")]])),
            "sess".to_string(),
            crate::prompt::system_prompt(&[], Vec::new()),
            policy,
            None,
            None,
            rx_user,
            None,
            rx_control,
            tx_agent,
            cancel,
            None,
            None,
            None,
            crate::compact::Limits::default(),
        ));
        let listener = bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, session, TOKEN.to_string()));
        let http = reqwest::Client::new();

        for text in ["first", "second"] {
            assert_eq!(
                post(&http, format!("{base}/prompt"), json!({"text": text})).await,
                StatusCode::OK
            );
            wait_state(&http, &base, |s| s["working"] == false).await;
        }
        let state = get_json(&http, format!("{base}/state")).await;
        let entries = state["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        let first = &entries[0];
        assert_eq!(
            (&first["index"], &first["kind"], &first["label"]),
            (&json!(0), &json!("user"), &json!("first"))
        );
        assert_eq!(first["method"], "estimated");
        assert!(first["input"].as_u64().unwrap() > 0);
        // The second call sent the first message again.
        assert_eq!(first["resends"], 1);
        assert_eq!(entries[1]["label"], "second");
        assert_eq!(entries[1]["resends"], 0);
    }

    #[tokio::test]
    async fn context_returns_the_breakdown() {
        let (base, _) = start().await;
        let context = get_json(&reqwest::Client::new(), format!("{base}/context")).await;
        assert_eq!(context["items"][0]["label"], "system prompt");
        assert_eq!(context["total_bytes"], 3);
    }

    #[tokio::test]
    async fn browser_and_foreign_host_requests_are_refused() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        let from_page = http
            .post(format!("{base}/approve"))
            .header("origin", "https://example.com")
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(from_page.status().as_u16(), 403);
        let rebound = http
            .get(format!("{base}/state"))
            .header("host", "evil.example:7878")
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(rebound.status().as_u16(), 403);
    }

    /// Anything on the machine can reach the port, so the port is not the credential.
    #[tokio::test]
    async fn a_request_without_the_token_is_refused() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        for request in [
            http.get(format!("{base}/state")),
            http.get(format!("{base}/events")),
            http.post(format!("{base}/interrupt")),
            http.get(format!("{base}/state")).header(TOKEN_HEADER, ""),
            http.get(format!("{base}/state"))
                .header(TOKEN_HEADER, "test-toke"),
            http.get(format!("{base}/state"))
                .header(TOKEN_HEADER, "test-token-"),
            http.get(format!("{base}/state"))
                .header(TOKEN_HEADER, "TEST-TOKEN"),
        ] {
            let refused = request.send().await.unwrap();
            assert_eq!(refused.status().as_u16(), 403);
        }
        // The one that was told.
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["model"],
            "test-model"
        );
    }

    #[tokio::test]
    async fn hooks_are_listed_over_http() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        let listed = get_json(&http, format!("{base}/hooks")).await["hooks"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(listed.starts_with("no hooks: "), "{listed}");
    }

    /// A headless run is exactly where nobody can answer a prompt, so it is where a rule
    /// has to be settable without one.
    #[tokio::test]
    async fn a_rule_can_be_added_over_http() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        assert!(
            !get_json(&http, format!("{base}/permissions")).await["permissions"]
                .as_str()
                .unwrap()
                .contains("Bash(cargo test:*)")
        );
        assert_eq!(
            post(
                &http,
                format!("{base}/allow"),
                json!({"rule": "Bash(cargo test:*)"})
            )
            .await,
            StatusCode::OK
        );
        let shown = get_json(&http, format!("{base}/permissions")).await["permissions"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(shown.contains("Bash(cargo test:*)"), "{shown}");
        // A rule that does not parse is the caller's mistake, not a silent no-op.
        assert!(
            post(&http, format!("{base}/allow"), json!({"rule": "Bash(rm"}))
                .await
                .is_client_error()
        );
    }

    #[tokio::test]
    async fn the_transcript_index_gives_turns_finals_and_expandable_items() {
        use crate::entries::Entry;
        let (base, _, session) = start_session().await;
        let long = format!("line one\n{}", "x".repeat(25_000));
        session.entries().list.extend([
            Entry::Info("notice".into()),
            Entry::User("first ask".into()),
            Entry::Reasoning("thinking\nmore".into()),
            Entry::Command {
                tool: "bash".into(),
                summary: "cargo test --lib".into(),
            },
            Entry::Output(long.clone()),
            Entry::Assistant("an interim note".into()),
            Entry::Assistant("the answer".into()),
            Entry::Done("1s".into()),
            Entry::User("p".repeat(600)),
        ]);
        let http = reqwest::Client::new();
        let index = get_json(&http, format!("{base}/transcript/index")).await;
        let turns = index["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 3, "{index}");
        assert!(index["seq"].is_u64());
        assert_eq!(turns[0]["turn"], 0);
        assert_eq!(turns[0]["prompt"], "");
        let first = &turns[1];
        assert_eq!(first["turn"], 1);
        assert_eq!(first["prompt"], "first ask");
        assert_eq!(first["final"], "the answer");
        assert_eq!(first["working"], false);
        let items = first["items"].as_array().unwrap();
        assert_eq!(items.len(), 7);
        assert_eq!(
            items[2],
            json!({"n": 3, "kind": "tool_call", "label": "bash: cargo test --lib", "chars": 22})
        );
        assert_eq!(items[3]["kind"], "tool_output");
        assert_eq!(items[3]["label"], "line one");
        assert_eq!(items[3]["chars"], 25_009);
        assert_eq!(turns[2]["prompt"].as_str().unwrap().len(), 500);
        assert_eq!(turns[2]["final"], "");

        let since = get_json(&http, format!("{base}/transcript/index?since=2")).await;
        assert_eq!(since["turns"].as_array().unwrap().len(), 1);
        assert_eq!(since["turns"][0]["turn"], 2);

        let item = get_json(&http, format!("{base}/transcript/item?n=4")).await;
        assert_eq!(item["n"], 4);
        assert_eq!(item["kind"], "tool_output");
        assert_eq!(item["truncated"], true);
        assert_eq!(item["text"].as_str().unwrap().chars().count(), 20_000);
        assert!(long.starts_with(item["text"].as_str().unwrap()));
        let whole = get_json(&http, format!("{base}/transcript/item?n=6")).await;
        assert_eq!(
            whole,
            json!({"n": 6, "kind": "message", "text": "the answer", "truncated": false})
        );
        let missing = http
            .get(format!("{base}/transcript/item?n=99"))
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), 404);
        assert!(crate::relay::allowed("transcript/index", "GET"));
        assert!(crate::relay::allowed("transcript/item", "GET"));
    }

    #[tokio::test]
    async fn a_remote_controller_cannot_widen_what_runs_without_asking() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        let remote = |path: &str, body: Value| {
            http.post(format!("{base}{path}"))
                .header(TOKEN_HEADER, TOKEN)
                .header(REMOTE_HEADER, "relay")
                .json(&body)
                .send()
        };
        for (path, body) in [
            ("/mode", json!({"mode": "bypass"})),
            ("/trust", json!({})),
            ("/allow", json!({"rule": "Bash(cargo test:*)"})),
            ("/prompt", json!({"text": "/trust"})),
            ("/prompt", json!({"text": "  /allow Bash(rm:*)"})),
            ("/approve", json!({"remember": "prefix"})),
        ] {
            let response = remote(path, body.clone()).await.unwrap();
            assert_eq!(response.status(), 403, "{path} {body}");
            let why: Value = response.json().await.unwrap();
            assert!(
                why["error"]
                    .as_str()
                    .unwrap()
                    .contains("not from remote control")
            );
        }
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["mode"],
            "ask"
        );
        // What stays open: other modes, other commands, plain prompts' parsing.
        let auto = remote("/mode", json!({"mode": "auto"})).await.unwrap();
        assert_eq!(auto.status(), 200);
        let plan = remote("/prompt", json!({"text": "/plan"})).await.unwrap();
        assert_eq!(plan.status(), 200);
        // An exact rule passes the limit; with nothing pending it is the usual 409.
        let exact = remote("/approve", json!({"remember": "exact"}))
            .await
            .unwrap();
        assert_eq!(exact.status(), 409);
        // Locally, without the header, bypass is still a choice.
        assert_eq!(
            post(&http, format!("{base}/mode"), json!({"mode": "bypass"})).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn mode_is_set_over_http() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["mode"],
            "ask"
        );
        assert_eq!(
            post(&http, format!("{base}/mode"), json!({"mode": "bypass"})).await,
            StatusCode::OK
        );
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["mode"],
            "bypass"
        );
        assert!(
            post(&http, format!("{base}/mode"), json!({"mode": "yolo"}))
                .await
                .is_client_error()
        );
    }

    #[tokio::test]
    async fn effort_is_set_over_http_keeping_the_model() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        assert_eq!(
            post(&http, format!("{base}/model"), json!({"effort": "xhigh"})).await,
            StatusCode::OK
        );
        let state = get_json(&http, format!("{base}/state")).await;
        assert_eq!(
            (&state["model"], &state["effort"]),
            (&json!("test-model"), &json!("xhigh"))
        );
    }

    #[tokio::test]
    async fn a_goal_is_set_over_http() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        assert_eq!(
            post(
                &http,
                format!("{base}/goal"),
                json!({"text": "make it pass"})
            )
            .await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn retry_runs_a_turn_again_unless_one_is_running() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        assert_eq!(
            post(&http, format!("{base}/retry"), json!({})).await,
            StatusCode::OK
        );
        // The session is working on it, so there is nothing to run again yet.
        assert_eq!(
            get_json(&http, format!("{base}/state")).await["working"],
            true
        );
        assert_eq!(
            post(&http, format!("{base}/retry"), json!({})).await,
            StatusCode::CONFLICT
        );
    }

    /// A steer or retry sent again under the id it went with is answered once, as a
    /// prompt is.
    #[tokio::test]
    async fn a_resent_steer_or_retry_is_done_once() {
        let (base, _decision, session) = start_session().await;
        let http = reqwest::Client::new();
        let retry = json!({"id": "t1"});
        for _ in 0..2 {
            assert_eq!(
                post(&http, format!("{base}/retry"), retry.clone()).await,
                StatusCode::OK
            );
        }
        // A new id is a new retry, refused while that one runs.
        assert_eq!(
            post(&http, format!("{base}/retry"), json!({"id": "t2"})).await,
            StatusCode::CONFLICT
        );
        let (_mailbox, mut rx) = crate::agent::Mailbox::open(&session.mailboxes(), "a1");
        let steer = json!({"id": "a1", "text": "also the tests", "request": "s1"});
        for _ in 0..2 {
            assert_eq!(
                post(&http, format!("{base}/steer"), steer.clone()).await,
                StatusCode::OK
            );
        }
        assert_eq!(rx.try_recv().unwrap(), "also the tests");
        assert!(rx.try_recv().is_err(), "a resend reached the child");
        let other = json!({"id": "a1", "text": "something else", "request": "s1"});
        assert_eq!(
            post(&http, format!("{base}/steer"), other).await,
            StatusCode::CONFLICT
        );
        let snapshot = get_json(&http, format!("{base}/snapshot")).await;
        assert_eq!(snapshot["idempotent"], json!(["prompt", "steer", "retry"]));
    }

    #[tokio::test]
    async fn interrupt_needs_a_running_turn() {
        let (base, _) = start().await;
        let http = reqwest::Client::new();
        assert_eq!(
            post(&http, format!("{base}/interrupt"), json!({})).await,
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn one_child_is_interrupted_over_http() {
        let cancel = Arc::new(crate::agent::Cancel::default());
        let (tx_user, _) = mpsc::channel(1);
        let (tx_control, _) = mpsc::channel(1);
        let session = Session::new(
            "test-model".to_string(),
            "medium".to_string(),
            "router".to_string(),
            tx_user,
            tx_control,
            Arc::clone(&cancel),
            Arc::new(Policy::default()),
            None,
        );
        let listener = bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, Arc::clone(&session), TOKEN.to_string()));
        let flag = cancel.child("a1");
        let http = reqwest::Client::new();
        let url = |id: &str| format!("{base}/children/{id}/interrupt");

        assert_eq!(
            post(&http, url("zzzzzz"), json!({})).await,
            StatusCode::NOT_FOUND
        );
        assert!(!flag.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(post(&http, url("a1"), json!({})).await, StatusCode::OK);
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!cancel.stopped(), "the turn was not interrupted");
    }

    #[tokio::test]
    async fn private_http_schedule_does_not_persist() {
        let (base, session) = quiet().await;
        let dir = crate::tools::temp_dir();
        session.run_schedules(crate::schedules::Schedules::new(&dir, &dir, "private-http"));
        session.privacy.begin();
        session.privacy.finish(true);
        let http = reqwest::Client::new();
        assert_eq!(
            post(
                &http,
                format!("{base}/schedule"),
                json!({"spec":"in 20m", "text":"PRIVATE_HTTP_SCHEDULE"})
            )
            .await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(session.schedules().unwrap().active(), 0);
    }

    #[tokio::test]
    async fn schedules_are_set_listed_and_cancelled_over_http() {
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        let set = json!({"spec": "every 2h", "text": "poll", "times": 3, "lasts": "1d"});
        // A session whose schedules do not run has none to set.
        assert_eq!(
            post(&http, format!("{base}/schedule"), set.clone()).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let dir = crate::tools::temp_dir();
        session.run_schedules(crate::schedules::Schedules::new(&dir, &dir, "test-session"));

        let added: Value = http
            .post(format!("{base}/schedule"))
            .header(TOKEN_HEADER, TOKEN)
            .json(&set)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let row = &added["schedule"];
        assert_eq!(
            (&row["spec"], &row["fires_left"]),
            (&json!("every 2h"), &json!(3))
        );
        let id = row["id"].as_str().unwrap().to_string();
        for bad in [
            json!({"spec": "soon", "text": "x"}),
            json!({"spec": "in 20m check", "text": "x"}),
            json!({"spec": "in 20m", "text": "  "}),
            json!({"spec": "every 1h", "text": "x", "lasts": "60d"}),
            json!({"spec": "every 1h", "text": "x", "times": 0}),
        ] {
            assert_eq!(
                post(&http, format!("{base}/schedule"), bad.clone()).await,
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }

        let listed = get_json(&http, format!("{base}/schedules")).await;
        assert_eq!(listed["schedules"].as_array().unwrap().len(), 1, "{listed}");
        assert_eq!(listed["schedules"][0]["id"], id.as_str());
        assert_eq!(listed["unreadable"], json!([]));

        let cancel = json!({ "id": id });
        assert_eq!(
            post(&http, format!("{base}/schedule/cancel"), cancel.clone()).await,
            StatusCode::OK
        );
        assert_eq!(
            post(&http, format!("{base}/schedule/cancel"), cancel).await,
            StatusCode::NOT_FOUND
        );
        let listed = get_json(&http, format!("{base}/schedules")).await;
        assert_eq!(listed["schedules"], json!([]));
        // Without the token, as every other route.
        let status = http
            .get(format!("{base}/schedules"))
            .send()
            .await
            .unwrap()
            .status();
        assert_ne!(status.as_u16(), 200);
    }

    #[tokio::test]
    async fn monitors_are_live_redacted_and_authenticated_over_http() {
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        assert_eq!(
            get_json(&http, format!("{base}/monitors")).await,
            json!({"monitors":[]})
        );
        crate::redact::register("server-monitor-secret-72e1");
        let store = session.monitors();
        let id = store.add(crate::monitor::Spec {
            name:"bench".into(), command:"printf '%s' '{\"summary\":\"server-monitor-secret-72e1\",\"tracks\":[{\"id\":\"baseline\",\"current\":63,\"total\":65}]}'".into(),
            workdir:std::env::temp_dir(), interval_secs:1, timeout_secs:2, hooks:vec![],
        }).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while store.views()[0].snapshot.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let listed = get_json(&http, format!("{base}/monitors")).await;
        assert_eq!(
            listed["monitors"][0]["snapshot"]["tracks"][0]["current"],
            63.0
        );
        assert!(!listed.to_string().contains("server-monitor-secret-72e1"));
        assert_eq!(
            http.get(format!("{base}/monitors"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            403
        );
        assert_eq!(
            post(
                &http,
                format!("{base}/background/kill"),
                json!({"kind":"monitor","id":id})
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(store.views()[0].state, "stopped");
        store.control(&id, "dismiss").unwrap();
    }

    #[tokio::test]
    async fn background_is_listed_redacted_and_one_row_killed_over_http() {
        use crate::background::{Kind, tests::Fake, tests::row};
        let (base, session) = quiet().await;
        let http = reqwest::Client::new();
        assert_eq!(
            get_json(&http, format!("{base}/background")).await,
            json!({ "background": [] })
        );
        let dir = crate::tools::temp_dir();
        session.run_schedules(crate::schedules::Schedules::new(&dir, &dir, "test-session"));
        let reminder = session
            .schedules()
            .unwrap()
            .remind("in 20m check CI")
            .unwrap();
        crate::redact::register("server-bg-secret-4d7a");
        let mut bash = row(Kind::Bash, "900003", "running");
        bash.detail = "token server-bg-secret-4d7a\n".to_string();
        let fake = Fake::default();
        fake.0.lock().unwrap().extend([
            bash,
            row(Kind::Mcp, "fs", "connected"),
            row(Kind::Chrome, "900003", "rendering"),
        ]);
        session.watch_background(vec![Box::new(fake)]);

        let listed = get_json(&http, format!("{base}/background")).await;
        let rows = listed["background"].as_array().unwrap();
        let kinds: Vec<_> = rows.iter().map(|r| r["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["bash", "schedule", "mcp", "chrome"], "{listed}");
        assert_eq!(rows[0]["detail"], "token [REDACTED]\n");
        assert_eq!(rows[1]["id"], reminder.id.as_str());

        let kill = |body: Value| post(&http, format!("{base}/background/kill"), body);
        let cancel = json!({ "id": reminder.id });
        assert_eq!(kill(cancel.clone()).await, StatusCode::OK);
        assert_eq!(kill(cancel).await, StatusCode::NOT_FOUND);
        assert_eq!(kill(json!({ "id": "fs" })).await, StatusCode::CONFLICT);
        assert_eq!(
            kill(json!({ "id": "900003" })).await,
            StatusCode::BAD_REQUEST
        );
        // Not in the real table, so already ended.
        assert_eq!(
            kill(json!({ "id": "900003", "kind": "bash" })).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            kill(json!({ "id": "1", "kind": "dog" })).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let status = http
            .post(format!("{base}/background/kill"))
            .json(&json!({ "id": "fs" }))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status.as_u16(), 403);
        let status = http
            .get(format!("{base}/background"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status.as_u16(), 403);
    }

    /// A restarted server keeps its token, so a tunnel or a script reconnects as it was.
    #[test]
    fn a_token_file_is_created_once_and_read_back() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = crate::tools::temp_dir();
        let path = dir.join("nested/token");
        let first = token(Some(&path), Some("ignored-because-the-file-wins".into())).unwrap();
        assert!(first.shown().contains("written to"), "{}", first.shown());
        assert!(!first.shown().contains(&first.value));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let again = token(Some(&path), None).unwrap();
        assert_eq!(again.value, first.value);
        assert!(again.shown().contains("from"), "{}", again.shown());

        // A file anyone can read is not a secret any more.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(token(Some(&path), None).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        for bad in ["", "short\n", "has a space in the middle"] {
            std::fs::write(&path, bad).unwrap();
            assert!(token(Some(&path), None).is_err(), "{bad:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_env_token_is_checked_and_not_printed() {
        let from_env = token(None, Some("0123456789abcdef-env\n".into())).unwrap();
        assert_eq!(from_env.value, "0123456789abcdef-env");
        assert_eq!(from_env.shown(), format!("{TOKEN_HEADER} from {TOKEN_ENV}"));
        for bad in ["", "   ", "0123456789abcde"] {
            assert!(token(None, Some(bad.into())).is_err(), "{bad:?}");
        }
        let minted = token(None, None).unwrap();
        assert!(minted.shown().ends_with(&minted.value));
    }

    /// A server over a session whose project root is `root`.
    async fn rooted(root: &std::path::Path) -> String {
        rooted_with(root, crate::permissions::Rules::default()).await
    }

    async fn rooted_with(root: &std::path::Path, rules: crate::permissions::Rules) -> String {
        let (tx_user, _) = mpsc::channel(1);
        let (tx_control, _) = mpsc::channel(1);
        let policy = Policy::new(
            crate::permissions::Mode::Bypass,
            rules,
            None,
            root.to_path_buf(),
        );
        let session = Session::new(
            "test-model".to_string(),
            "medium".to_string(),
            "router".to_string(),
            tx_user,
            tx_control,
            Arc::new(crate::agent::Cancel::default()),
            Arc::new(policy),
            None,
        );
        let listener = bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(listener, session, TOKEN.to_string()));
        base
    }

    #[tokio::test]
    async fn files_are_read_only_from_inside_the_root_and_never_protected_ones() {
        use std::os::unix::fs::symlink;

        let dir = crate::tools::temp_dir();
        let (root, outside) = (dir.join("root"), dir.join("outside"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("src/a.txt"), b"hello\x00bytes").unwrap();
        std::fs::write(root.join(".env"), "KEY=1").unwrap();
        std::fs::write(root.join(".git/config"), "x").unwrap();
        std::fs::write(outside.join("secret"), "s").unwrap();
        symlink(outside.join("secret"), root.join("escape")).unwrap();
        symlink(root.join(".env"), root.join("innocent")).unwrap();
        symlink(&outside, root.join("out")).unwrap();
        let base = rooted(&root).await;
        let http = reqwest::Client::new();
        let get = |path: String| {
            let url = url::Url::parse_with_params(&format!("{base}/file"), [("path", path)]);
            http.get(url.unwrap()).header(TOKEN_HEADER, TOKEN).send()
        };
        let read = get("src/a.txt".into()).await.unwrap();
        assert_eq!(read.status().as_u16(), 200);
        assert_eq!(&read.bytes().await.unwrap()[..], b"hello\x00bytes");
        let inside = root.join("src/a.txt").to_string_lossy().into_owned();
        assert_eq!(get(inside).await.unwrap().status().as_u16(), 200);
        for (path, want) in [
            ("src/missing", 404),
            ("src", 400),
            ("", 400),
            ("../outside/secret", 403),
            ("src/../src/a.txt", 403),
            ("/etc/hosts", 403),
            ("escape", 403),
            ("out/secret", 403),
            (".env", 403),
            ("innocent", 403),
            (".git/config", 403),
            ("sub/.codex/auth.json", 403),
            ("id_ed25519", 403),
        ] {
            let status = get(path.into()).await.unwrap().status().as_u16();
            assert_eq!(status, want, "{path}");
        }
        let status = http
            .get(format!("{base}/file?path=src/a.txt"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status.as_u16(), 403);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_remote_upload_cannot_write_what_builds_or_the_shell_run() {
        let dir = crate::tools::temp_dir();
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let base = rooted(&root).await;
        let http = reqwest::Client::new();
        let put = |path: &str, remote: bool| {
            let url = url::Url::parse_with_params(&format!("{base}/upload"), [("path", path)]);
            let mut request = http
                .post(url.unwrap())
                .header(TOKEN_HEADER, TOKEN)
                .body(b"x".to_vec());
            if remote {
                request = request.header(REMOTE_HEADER, "relay");
            }
            async move { request.send().await.unwrap().status().as_u16() }
        };
        for path in [
            "Makefile",
            "sub/GNUmakefile",
            "./build.rs",
            "crates/a/Cargo.toml",
            "web/package.json",
            ".envrc",
            ".cargo/config.toml",
            ".github/workflows/ci.yml",
            ".vscode/tasks.json",
            "AGENTS.md",
            "docs/../CLAUDE.md",
            "PyProject.TOML",
        ] {
            assert_eq!(put(path, true).await, 403, "{path}");
        }
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "nothing written"
        );
        for path in [
            "notes/plan.md",
            "src/main.rs",
            "scripts/run.sh",
            "Makefile.txt",
        ] {
            assert_eq!(put(path, true).await, 200, "{path}");
        }
        // The terminal's own uploads are not limited this way.
        assert_eq!(put("Makefile", false).await, 200);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn uploads_stay_inside_the_root_and_overwrite_only_when_asked() {
        use std::os::unix::fs::symlink;

        let dir = crate::tools::temp_dir();
        let (root, outside) = (dir.join("root"), dir.join("outside"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("target"), "old").unwrap();
        symlink(&outside, root.join("out")).unwrap();
        symlink(outside.join("target"), root.join("link")).unwrap();
        let base = rooted(&root).await;
        let http = reqwest::Client::new();
        let put = |path: &str, overwrite: bool, body: Vec<u8>| {
            let mut query = vec![("path", path.to_string())];
            if overwrite {
                query.push(("overwrite", "1".to_string()));
            }
            let url = url::Url::parse_with_params(&format!("{base}/upload"), &query);
            let request = http
                .post(url.unwrap())
                .header(TOKEN_HEADER, TOKEN)
                .body(body);
            async move { request.send().await.unwrap().status().as_u16() }
        };
        assert_eq!(put("new/dir/f.bin", false, b"one".to_vec()).await, 200);
        assert_eq!(std::fs::read(root.join("new/dir/f.bin")).unwrap(), b"one");
        assert_eq!(put("new/dir/f.bin", false, b"two".to_vec()).await, 409);
        assert_eq!(std::fs::read(root.join("new/dir/f.bin")).unwrap(), b"one");
        assert_eq!(put("new/dir/f.bin", true, b"two".to_vec()).await, 200);
        assert_eq!(std::fs::read(root.join("new/dir/f.bin")).unwrap(), b"two");
        for (path, want) in [
            ("out/planted", 403),
            ("out/target", 403),
            ("link", 403),
            ("../outside/planted", 403),
            ("/tmp/planted", 403),
            (".git/hooks/pre-commit", 403),
            (".env", 403),
            (".bhai/config.toml", 403),
            ("new", 409),
        ] {
            assert_eq!(put(path, true, b"x".to_vec()).await, want, "{path}");
        }
        assert!(!outside.join("planted").exists());
        assert_eq!(std::fs::read(outside.join("target")).unwrap(), b"old");
        assert!(!root.join(".git").exists());
        let big = vec![0u8; FILE_LIMIT as usize + 1];
        assert_eq!(put("big.bin", false, big).await, 413);
        assert!(!root.join("big.bin").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The user's own deny rules reach the file routes as they reach the tools, whatever
    /// the mode, and by where a link leads as well as by its name.
    #[tokio::test]
    async fn file_routes_honour_the_users_deny_rules() {
        use crate::permissions::rules::Rule;
        use std::os::unix::fs::symlink;

        let dir = crate::tools::temp_dir();
        let root = dir.join("root");
        std::fs::create_dir_all(root.join("private")).unwrap();
        std::fs::create_dir_all(root.join("locked")).unwrap();
        std::fs::create_dir_all(root.join("frozen")).unwrap();
        std::fs::write(root.join("private/notes"), "n").unwrap();
        std::fs::write(root.join("locked/a"), "a").unwrap();
        std::fs::write(root.join("open"), "o").unwrap();
        symlink(root.join("private/notes"), root.join("alias")).unwrap();
        let rule = |text: &str| Rule::parse(text).unwrap();
        let rules = crate::permissions::Rules {
            deny: vec![
                rule("Read(/private/**)"),
                rule("Write(/locked/**)"),
                rule("Edit(/frozen/**)"),
            ],
            ..Default::default()
        };
        let base = rooted_with(&root, rules).await;
        let http = reqwest::Client::new();
        let get = |path: &str| {
            let url = url::Url::parse_with_params(&format!("{base}/file"), [("path", path)]);
            let request = http.get(url.unwrap()).header(TOKEN_HEADER, TOKEN);
            async move { request.send().await.unwrap().status().as_u16() }
        };
        let put = |path: &str| {
            let query = [("path", path), ("overwrite", "1")];
            let url = url::Url::parse_with_params(&format!("{base}/upload"), query);
            let request = http
                .post(url.unwrap())
                .header(TOKEN_HEADER, TOKEN)
                .body("x");
            async move { request.send().await.unwrap().status().as_u16() }
        };
        for (path, want) in [
            ("private/notes", 403),
            ("alias", 403),
            ("locked/a", 200),
            ("open", 200),
        ] {
            assert_eq!(get(path).await, want, "read {path}");
        }
        for (path, want) in [
            ("locked/a", 403),
            ("locked/new", 403),
            ("frozen/new", 403),
            ("private/notes", 200),
            ("open", 200),
        ] {
            assert_eq!(put(path).await, want, "write {path}");
        }
        assert_eq!(std::fs::read(root.join("locked/a")).unwrap(), b"a");
        assert!(!root.join("frozen/new").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
