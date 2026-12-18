//! `bhai daemon`: the one process per machine a paired phone reaches through the relay.
//! It lists the sessions live on this machine, starts new ones in folders under the
//! configured `[remote] roots`, stops them, and forwards each one's control routes.

use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use axum::body::Bytes;
use axum::extract::{Path as Route, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::OnceCell;

use crate::audit::{self, Audit};
use crate::config::Config;
use crate::hub::{self, Hub};
use crate::server::{self, TOKEN_HEADER};
use crate::{peers, sessions, shutdown, terminal_host};

/// How long a new session may take to register: config, MCP servers and the
/// terminal's own queries come first.
const START: Duration = Duration::from_secs(60);
/// How long a stopped session gets past its own wind-down before it is killed.
const GRACE: Duration = Duration::from_secs(5);
/// The wait after another daemon of this machine took the relay link, doubled for each
/// time in a row, up to `REPLACED_MAX`.
const REPLACED_WAIT: Duration = Duration::from_secs(30);
const REPLACED_MAX: Duration = Duration::from_secs(15 * 60);
/// Session starts remembered by request id, so a retried start opens one session.
const STARTS: usize = 256;
/// How many recently used project folders `/folders` lists.
const RECENT: usize = 30;
/// How many directories `/folders` looks through for them, at most.
const SCAN: usize = 4000;
/// A request body the daemon reads, other than an upload forwarded to a session.
const BODY: usize = 64 * 1024;

/// `[remote] roots` as directories that exist, `~` expanded and symlinks resolved.
pub fn roots(configured: &[String], home: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = configured
        .iter()
        .filter_map(|root| expand(root, home))
        .filter_map(|root| root.canonicalize().ok())
        .filter(|root| root.is_dir())
        .collect();
    found.dedup();
    found
}

fn expand(path: &str, home: &Path) -> Option<PathBuf> {
    let path = path.trim();
    if path == "~" {
        return Some(home.to_path_buf());
    }
    match path.strip_prefix("~/") {
        Some(rest) => Some(home.join(rest)),
        None => Some(PathBuf::from(path)).filter(|p| p.is_absolute()),
    }
}

/// The directory `requested` names, if a phone may start a session there: absolute or
/// under `~`, no `..`, an existing directory, and inside one of `roots` once every
/// symlink on the way is resolved.
pub fn folder(requested: &str, roots: &[PathBuf], home: &Path) -> Result<PathBuf, String> {
    if roots.is_empty() {
        return Err(
            "starting sessions remotely is off: set [remote] roots in ~/.config/bhai/config.toml"
                .into(),
        );
    }
    if requested.is_empty() || requested.len() > 4096 || requested.contains('\0') {
        return Err("invalid folder".into());
    }
    let path = expand(requested, home).ok_or("the folder must be an absolute path or under ~")?;
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("the folder may not contain ..".into());
    }
    let resolved = path
        .canonicalize()
        .map_err(|_| format!("{} does not exist", path.display()))?;
    if !resolved.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    if !roots.iter().any(|root| resolved.starts_with(root)) {
        return Err(format!(
            "{} is outside the folders [remote] roots allows",
            path.display()
        ));
    }
    Ok(resolved)
}

/// What the daemon writes for `bhai daemon status` and local clients: where it listens.
#[derive(Debug, Serialize, Deserialize)]
pub struct Running {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    /// The relay its link is up to, if any; a `--rc` session on the same relay leaves its
    /// remote control to the daemon then.
    #[serde(default)]
    pub linked: Option<String>,
}

/// Write `running` where `running` reads it, whole or not at all.
fn write_running(home: &Path, running: &Running) -> Result<()> {
    let staging = state_dir(home).join(format!(".daemon-{}.tmp", server::mint()));
    sessions::private_write(&staging, &serde_json::to_string(running)?)?;
    if let Err(error) = std::fs::rename(&staging, running_path(home)) {
        let _ = std::fs::remove_file(&staging);
        return Err(error.into());
    }
    Ok(())
}

/// Whether a running daemon's link is up to `relay`.
pub fn carries(home: &Path, relay: &str) -> bool {
    running(home).is_some_and(|running| running.linked.as_deref() == Some(relay))
}

/// `~/.bhai`, where the daemon keeps its lock, its address and its log.
pub fn state_dir(home: &Path) -> PathBuf {
    home.join(".bhai")
}

fn running_path(home: &Path) -> PathBuf {
    state_dir(home).join("daemon.json")
}

/// The running daemon's address, if its lock is held.
pub fn running(home: &Path) -> Option<Running> {
    let lock = std::fs::File::open(state_dir(home).join("daemon.lock")).ok()?;
    if lock.try_lock().is_ok() {
        return None;
    }
    serde_json::from_slice(&std::fs::read(running_path(home)).ok()?).ok()
}

/// This machine's hostname.
pub fn hostname() -> String {
    let mut buffer = [0u8; 256];
    #[allow(unsafe_code)]
    // SAFETY: the buffer is writable for its whole length, which is what is passed.
    let done = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0;
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    match done {
        true => String::from_utf8_lossy(&buffer[..end]).into_owned(),
        false => "unknown".into(),
    }
}

/// One start the daemon remembers: its request id, a hash of what was asked, its answer.
type Start = (String, [u8; 32], Arc<OnceCell<(StatusCode, Value)>>);

/// The daemon: what it needs to start sessions and find them.
pub struct Machine {
    home: PathBuf,
    /// The peer registry, where every live session on the machine is listed.
    active: PathBuf,
    http: reqwest::Client,
    /// Starts by request id, with a hash of what was asked, oldest first.
    starts: Mutex<VecDeque<Start>>,
    /// The PATH sessions it starts get, when not its own.
    path: Option<String>,
    /// Pairing, and the end-to-end channels phones open through the relay.
    pub(crate) host: Arc<crate::e2e::Host>,
    /// Every live session's card, kept current by [`hub::supervise`] once `run` starts it.
    pub(crate) hub: Arc<Hub>,
    /// What remote requests asked of the machine.
    audit: Arc<Audit>,
}

/// `POST /sessions/new`. No trust, and of the modes only `ask` or `auto`; without one
/// a session the phone starts runs as the config says. `resume` is a saved session of
/// `folder` to continue.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct New {
    pub folder: String,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
}

/// How many saved sessions `GET /saved` lists.
const SAVED: usize = 50;

/// A model or effort name, kept to what one can be, so it can only ever be one argument.
fn plain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

fn failure(status: StatusCode, message: &str) -> (StatusCode, Value) {
    (status, json!({ "error": message }))
}

fn reply((status, body): (StatusCode, Value)) -> Response {
    (status, Json(body)).into_response()
}

impl Machine {
    pub fn new(home: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            active: home.join(".config/bhai/active"),
            home: home.clone(),
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("a plain client builds"),
            starts: Mutex::default(),
            path: None,
            host: Arc::new(crate::e2e::Host::new(home.clone())),
            hub: Arc::default(),
            audit: Arc::new(Audit::new(&home)),
        })
    }

    /// As `new`, starting sessions with `path` as their PATH.
    pub fn with_path(home: PathBuf, path: Option<String>) -> Arc<Self> {
        let mut machine = Arc::into_inner(Self::new(home)).expect("just made");
        machine.path = path;
        Arc::new(machine)
    }

    /// The peer registry it finds sessions in.
    pub(crate) fn active(&self) -> &Path {
        &self.active
    }

    fn config(&self) -> Config {
        Config::load_global(Some(&self.home)).unwrap_or_else(|e| {
            eprintln!("bhai: daemon: {e:#}; using defaults");
            Config::default()
        })
    }

    /// What the phone shows for this machine.
    pub fn about(&self) -> Value {
        let config = self.config();
        let hostname = hostname();
        json!({
            "hostname": hostname,
            "name": config.remote.name.unwrap_or_else(|| hostname.clone()),
            "version": env!("CARGO_PKG_VERSION"),
        })
    }

    async fn sessions(&self) -> Value {
        let rows: Vec<Value> = peers::list(&self.active)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|info| {
                json!({
                    "id": info.id,
                    "title": info.name.or(info.title),
                    "project": info.cwd,
                    "working": info.working,
                    "attached": info.attached.unwrap_or(false),
                })
            })
            .collect();
        json!({ "sessions": rows })
    }

    /// Start a session once per `request`; a retry of the same start gets the first
    /// one's answer, a different start under the same id a 409.
    async fn start(self: &Arc<Self>, request: String, new: New) -> (StatusCode, Value) {
        let hash: [u8; 32] = Sha256::digest(serde_json::to_vec(&new).unwrap_or_default()).into();
        let cell = {
            let mut starts = self.starts.lock().unwrap_or_else(|e| e.into_inner());
            match starts.iter().find(|(id, _, _)| *id == request) {
                Some((_, seen, _)) if *seen != hash => {
                    return failure(
                        StatusCode::CONFLICT,
                        "request id was used for a different start",
                    );
                }
                Some((_, _, cell)) => Arc::clone(cell),
                None => {
                    if starts.len() >= STARTS {
                        starts.pop_front();
                    }
                    let cell = Arc::new(OnceCell::new());
                    starts.push_back((request.clone(), hash, Arc::clone(&cell)));
                    cell
                }
            }
        };
        let machine = Arc::clone(self);
        // Run apart from the caller, so a dropped connection does not leave it half done.
        let task = tokio::spawn(async move {
            cell.get_or_init(|| machine.open(request, new))
                .await
                .clone()
        });
        task.await
            .unwrap_or_else(|_| failure(StatusCode::INTERNAL_SERVER_ERROR, "the start failed"))
    }

    async fn open(&self, request: String, new: New) -> (StatusCode, Value) {
        let config = self.config();
        let roots = roots(&config.remote.roots, &self.home);
        let folder = match folder(&new.folder, &roots, &self.home) {
            Ok(folder) => folder,
            Err(why) => return failure(StatusCode::FORBIDDEN, &why),
        };
        let mut args = vec!["-C".to_string(), folder.display().to_string()];
        match new.mode.as_deref() {
            None => {}
            Some(mode @ ("ask" | "auto")) => args.push(format!("--mode={mode}")),
            Some(_) => {
                return failure(
                    StatusCode::BAD_REQUEST,
                    "mode must be ask or auto; bypass is only for the terminal",
                );
            }
        }
        if let Some(id) = &new.resume {
            if !peers::valid_id(id) {
                return failure(StatusCode::BAD_REQUEST, "invalid session id to resume");
            }
            let saved = sessions::list(&folder.join(sessions::DIR));
            if !saved.iter().any(|s| s.id == *id && s.details.is_ok()) {
                return failure(
                    StatusCode::NOT_FOUND,
                    "no such saved session in that folder",
                );
            }
            if peers::held(&self.active, id) {
                return failure(StatusCode::CONFLICT, "that session is already running");
            }
            args.push(format!("--resume={id}"));
        }
        for (flag, value) in [("--model", &new.model), ("--effort", &new.effort)] {
            if let Some(value) = value {
                if !plain(value) {
                    return failure(StatusCode::BAD_REQUEST, &format!("invalid {flag}"));
                }
                args.push(format!("{flag}={value}"));
            }
        }
        if let Some(prompt) = &new.prompt
            && prompt.len() > peers::MAX_MESSAGE * 4
        {
            return failure(StatusCode::PAYLOAD_TOO_LARGE, "the prompt is too long");
        }
        let env: Vec<(String, String)> = self
            .path
            .iter()
            .map(|path| ("PATH".to_string(), path.clone()))
            .collect();
        let started = match terminal_host::start_detached(args, &folder, &env).await {
            Ok(started) => started,
            Err(e) => {
                return failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("cannot start a session: {e:#}"),
                );
            }
        };
        let terminal_host::Detached { socket, mut host } = started;
        let deadline = Instant::now() + START;
        let id = loop {
            if let Some(id) = peers::on_terminal(&self.active, &socket).await {
                break id;
            }
            if let Ok(Some(status)) = host.try_wait() {
                let said = terminal_host::take_failure_text(&socket);
                let said = if said.is_empty() {
                    status.to_string()
                } else {
                    said
                };
                return failure(
                    StatusCode::BAD_GATEWAY,
                    &format!("the session did not start: {said}"),
                );
            }
            if Instant::now() > deadline {
                let _ = host.start_kill();
                let _ = host.wait().await;
                return failure(
                    StatusCode::GATEWAY_TIMEOUT,
                    "the session did not start in time",
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // Reaped here; the session outlives the daemon if the daemon goes first.
        tokio::spawn(async move {
            let _ = host.wait().await;
        });
        eprintln!("bhai: daemon started session {id} in {}", folder.display());
        let mut answer = json!({ "id": id });
        if let Some(prompt) = new.prompt.filter(|p| !p.trim().is_empty()) {
            let sent = self
                .forward(&id, Method::POST, "prompt", None, "application/json", {
                    Bytes::from(json!({ "text": prompt, "id": request }).to_string())
                })
                .await;
            if !sent.0.is_success() {
                let why = sent.2["error"].as_str().unwrap_or("refused").to_string();
                answer["prompt_error"] = json!(why);
            }
        }
        (StatusCode::OK, answer)
    }

    /// SIGTERM the session, as the terminal's own signal handling winds one down, and
    /// kill it if it outlasts that.
    async fn stop(&self, id: &str) -> (StatusCode, Value) {
        let target = match peers::target(&self.active, id).await {
            Ok(target) => target,
            Err(_) => return failure(StatusCode::NOT_FOUND, "no such live session"),
        };
        let Ok(pid) = i32::try_from(target.pid) else {
            return failure(StatusCode::CONFLICT, "the session's pid is invalid");
        };
        if pid <= 0 {
            return failure(
                StatusCode::CONFLICT,
                "this session was started by an older bhai; stop it on the machine",
            );
        }
        let gone = |wait: Duration| async move {
            tokio::time::timeout(wait, async {
                while peers::held(&self.active, id) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .is_ok()
        };
        signal(pid, libc::SIGTERM);
        if !gone(shutdown::SETTLE + GRACE).await {
            signal(pid, libc::SIGKILL);
            if !gone(GRACE).await {
                return failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the session did not stop",
                );
            }
        }
        peers::clear_dead(&self.active, &target.id);
        eprintln!("bhai: daemon stopped session {}", target.id);
        (StatusCode::OK, json!({ "stopped": true }))
    }

    /// The saved sessions of `folder`, a folder under the roots, newest first.
    fn saved(&self, requested: &str) -> (StatusCode, Value) {
        let roots = roots(&self.config().remote.roots, &self.home);
        let folder = match folder(requested, &roots, &self.home) {
            Ok(folder) => folder,
            Err(why) => return failure(StatusCode::FORBIDDEN, &why),
        };
        let dir = folder.join(sessions::DIR);
        let rows: Vec<Value> = sessions::list(&dir)
            .into_iter()
            .filter_map(|summary| {
                let details = summary.details.ok()?;
                let name = sessions::read_name(&dir.join(&summary.id).join("name.json"))
                    .ok()
                    .flatten();
                let updated: chrono::DateTime<chrono::Utc> = summary.modified.into();
                Some(json!({
                    "id": summary.id,
                    "title": name.or(details.first).unwrap_or_default(),
                    "project": folder.display().to_string(),
                    "updated": updated.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "items": details.items,
                }))
            })
            .take(SAVED)
            .collect();
        (StatusCode::OK, json!({ "sessions": rows }))
    }

    /// `[remote] roots`, and project folders under them with saved sessions, newest
    /// first.
    fn folders(&self) -> Value {
        let roots = roots(&self.config().remote.roots, &self.home);
        let mut found = Vec::new();
        let mut budget = SCAN;
        for root in &roots {
            let mut queue = VecDeque::from([(root.clone(), 0)]);
            while let Some((dir, depth)) = queue.pop_front() {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                if let Ok(meta) = std::fs::metadata(dir.join(sessions::DIR))
                    && meta.is_dir()
                {
                    found.push((meta.modified().ok(), dir.clone()));
                }
                if depth >= 3 {
                    continue;
                }
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with('.') || matches!(name.as_ref(), "node_modules" | "target") {
                        continue;
                    }
                    // Not followed: a symlink could lead out of the root.
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        queue.push_back((entry.path(), depth + 1));
                    }
                }
            }
        }
        found.sort_by_key(|f| std::cmp::Reverse(f.0));
        found.dedup_by(|a, b| a.1 == b.1);
        let recent: Vec<Value> = found
            .into_iter()
            .take(RECENT)
            .map(|(_, path)| {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                json!({ "path": path, "name": name })
            })
            .collect();
        json!({ "roots": roots, "recent": recent })
    }

    /// Stop every live session doing anything without the user: `ask` mode, its goal
    /// paused, its queue cleared, a pending approval rejected and its turn interrupted.
    /// Each step's status is answered, per session.
    async fn freeze(&self) -> Value {
        let live = peers::list(&self.active).await.unwrap_or_default();
        let frozen =
            futures_util::future::join_all(live.iter().map(|info| self.freeze_one(&info.id))).await;
        json!({ "frozen": frozen })
    }

    async fn freeze_one(&self, id: &str) -> Value {
        let (_, _, state, _) = self
            .forward(
                id,
                Method::GET,
                "state",
                None,
                "application/json",
                Bytes::new(),
            )
            .await;
        let post = |route: &'static str, body: Value| async move {
            let body = Bytes::from(body.to_string());
            let (status, ..) = self
                .forward(id, Method::POST, route, None, "application/json", body)
                .await;
            (route, json!(status.as_u16()))
        };
        // The order keeps each step from undoing one before it: the goal and the queue
        // would otherwise start a turn again once the interrupted one ends.
        let mut steps = vec![post("mode", json!({"mode": "ask"})).await];
        if state["goal"]["state"] == "active" {
            steps.push(post("goal", json!({"text": "pause"})).await);
        }
        steps.push(post("queue/clear", json!({})).await);
        if let Some(pending) = state["pending"]["id"].as_u64() {
            steps.push(post("reject", json!({"id": pending})).await);
        }
        if state["working"] == true {
            steps.push(post("interrupt", json!({})).await);
        }
        let steps: serde_json::Map<String, Value> = steps
            .into_iter()
            .map(|(route, status)| (route.to_string(), status))
            .collect();
        json!({ "id": id, "steps": steps })
    }

    /// Send a control request on to session `id` on its own port, with its token.
    pub(crate) async fn forward(
        &self,
        id: &str,
        method: Method,
        route: &str,
        query: Option<&str>,
        content_type: &str,
        body: Bytes,
    ) -> (StatusCode, String, Value, Bytes) {
        let fail = |status: StatusCode, message: &str| {
            let body = json!({ "error": message });
            (
                status,
                "application/json".to_string(),
                body.clone(),
                Bytes::from(body.to_string()),
            )
        };
        if !crate::relay::allowed(route, method.as_str()) {
            return fail(StatusCode::NOT_FOUND, "unknown remote-control route");
        }
        let Ok(target) = peers::target(&self.active, id).await else {
            return fail(StatusCode::NOT_FOUND, "session is offline");
        };
        let url = match query {
            Some(query) => format!("{}/{route}?{query}", target.base),
            None => format!("{}/{route}", target.base),
        };
        let Ok(method) = reqwest::Method::from_bytes(method.as_str().as_bytes()) else {
            return fail(StatusCode::METHOD_NOT_ALLOWED, "unknown method");
        };
        let sent = self
            .http
            .request(method, url)
            .header(TOKEN_HEADER, &target.token)
            // The daemon serves these routes for its relay link, so each one is remote.
            .header(server::REMOTE_HEADER, "daemon")
            .header(header::CONTENT_TYPE, content_type)
            .body(body)
            // A long-poll holds its answer up to `server::POLL_WAIT`.
            .timeout(Duration::from_secs(server::POLL_WAIT + 10))
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(_) => return fail(StatusCode::BAD_GATEWAY, "local session request failed"),
        };
        let status =
            StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        match response.bytes().await {
            Ok(bytes) => {
                let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                (status, content_type, value, bytes)
            }
            Err(_) => fail(StatusCode::BAD_GATEWAY, "local session request failed"),
        }
    }
}

fn signal(pid: i32, signal: i32) {
    #[allow(unsafe_code)]
    // SAFETY: only sends a signal, to a pid a live session just reported as its own.
    unsafe {
        libc::kill(pid, signal);
    }
}

/// The daemon's routes, without the token check, which [`serve`] and the relay link
/// each put in front of them.
fn routes(machine: Arc<Machine>) -> Router {
    Router::new()
        .route(
            "/info",
            get(|State(m): State<Arc<Machine>>| async move { Json(m.about()) }),
        )
        .route(
            "/sessions",
            get(|State(m): State<Arc<Machine>>| async move { Json(m.sessions().await) }),
        )
        .route(
            "/cards",
            get(|State(m): State<Arc<Machine>>| async move { Json(m.hub.cards()) }),
        )
        .route("/events", get(events))
        .route("/audit", get(read_audit))
        .route(
            "/freeze",
            post(|State(m): State<Arc<Machine>>| async move { Json(m.freeze().await) }),
        )
        .route("/sessions/new", post(start))
        .route("/sessions/{id}/stop", post(stop))
        .route("/sessions/{id}/{*route}", get(proxy).post(proxy))
        .route(
            "/folders",
            get(|State(m): State<Arc<Machine>>| async move { Json(m.folders()) }),
        )
        .route("/saved", get(saved))
        .route("/pair/waiting", get(pair_waiting))
        .route("/pair/decide", post(pair_decide))
        .route(
            "/pair/open",
            post(|State(m): State<Arc<Machine>>| async move {
                m.host.open_pairing();
                Json(json!({ "open": true }))
            }),
        )
        .route(
            "/pair/close",
            post(|State(m): State<Arc<Machine>>| async move {
                m.host.close_pairing();
                Json(json!({ "closed": true }))
            }),
        )
        .with_state(machine)
}

/// `GET /pair/waiting`, for `bhai pair`: opens pairing while it keeps asking, and
/// answers the requests waiting for a yes or no, waiting up to 10s for one.
async fn pair_waiting(State(machine): State<Arc<Machine>>) -> Response {
    let linked = machine.host.origin();
    let mut answer = machine.host.waiting(Duration::from_secs(10)).await;
    answer["relay"] = json!(linked);
    Json(answer).into_response()
}

#[derive(Deserialize)]
struct Decision {
    pairing: String,
    approve: bool,
}

async fn pair_decide(State(machine): State<Arc<Machine>>, body: Bytes) -> Response {
    let Ok(decision) = serde_json::from_slice::<Decision>(&body) else {
        return reply(failure(
            StatusCode::BAD_REQUEST,
            "expected {pairing, approve}",
        ));
    };
    match machine.host.decide(&decision.pairing, decision.approve) {
        Ok(value) => Json(value).into_response(),
        Err(refusal) => (
            StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(refusal.body()),
        )
            .into_response(),
    }
}

pub(crate) fn router(machine: Arc<Machine>, token: String) -> Router {
    let audit = Arc::clone(&machine.audit);
    routes(machine)
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            audited(Arc::clone(&audit), request, next)
        }))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let token = token.clone();
            async move { server::local_only(&token, request, next).await }
        }))
}

/// Record each remote POST, with the device it came from, once it is answered.
async fn audited(audit: Arc<Audit>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    if request.method() != Method::POST || !headers.contains_key(server::REMOTE_HEADER) {
        return next.run(request).await;
    }
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    let (device, id) = (text(server::DEVICE_HEADER), text("x-bhai-request-id"));
    let path = request.uri().path().to_string();
    let response = next.run(request).await;
    let entry = audit::Entry {
        device,
        path,
        request: id,
        status: response.status().as_u16(),
    };
    let written = tokio::task::spawn_blocking(move || audit.record(entry)).await;
    if let Ok(Err(e)) = written {
        eprintln!("bhai: daemon: could not write the audit log: {e:#}");
    }
    response
}

#[derive(Deserialize)]
struct AuditQuery {
    before: Option<u64>,
    limit: Option<usize>,
}

/// `GET /audit`: the remote requests recorded, newest first, a page at a time.
async fn read_audit(
    State(machine): State<Arc<Machine>>,
    axum::extract::Query(query): axum::extract::Query<AuditQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(audit::PAGE).clamp(1, audit::PAGE_MAX);
    let audit = Arc::clone(&machine.audit);
    let page = tokio::task::spawn_blocking(move || audit.read(query.before, limit)).await;
    reply(page.map_or_else(
        |_| failure(StatusCode::INTERNAL_SERVER_ERROR, "reading failed"),
        |page| (StatusCode::OK, page),
    ))
}

/// The request id a caller sent, or one minted for a caller that sent none.
fn request_id(headers: &HeaderMap) -> Option<String> {
    match headers.get("x-bhai-request-id").map(|h| h.to_str()) {
        None => Some(uuid::Uuid::new_v4().to_string()),
        Some(Ok(id)) if uuid::Uuid::parse_str(id).is_ok() => Some(id.to_string()),
        Some(_) => None,
    }
}

async fn start(State(machine): State<Arc<Machine>>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(request) = request_id(&headers) else {
        return reply(failure(
            StatusCode::BAD_REQUEST,
            "request id must be a UUID",
        ));
    };
    if body.len() > BODY {
        return reply(failure(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the body is too large",
        ));
    }
    let new: New = match serde_json::from_slice(&body) {
        Ok(new) => new,
        Err(e) => return reply(failure(StatusCode::BAD_REQUEST, &e.to_string())),
    };
    reply(machine.start(request, new).await)
}

#[derive(Deserialize)]
struct SavedQuery {
    folder: String,
}

async fn saved(
    State(machine): State<Arc<Machine>>,
    axum::extract::Query(query): axum::extract::Query<SavedQuery>,
) -> Response {
    // Reading and loading every transcript is file work; keep it off the reactor.
    let answer = tokio::task::spawn_blocking(move || machine.saved(&query.folder)).await;
    reply(answer.unwrap_or_else(|_| failure(StatusCode::INTERNAL_SERVER_ERROR, "listing failed")))
}

async fn stop(State(machine): State<Arc<Machine>>, Route(id): Route<String>) -> Response {
    reply(machine.stop(&id).await)
}

async fn proxy(
    State(machine): State<Arc<Machine>>,
    Route((id, route)): Route<(String, String)>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let limit = match route.as_str() {
        "upload" => server::FILE_LIMIT as usize,
        _ => BODY,
    };
    let Ok(body) = axum::body::to_bytes(body, limit).await else {
        return reply(failure(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the body is too large",
        ));
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("application/json");
    let (status, content_type, _, bytes) = machine
        .forward(&id, method, &route, uri.query(), content_type, body)
        .await;
    let mut response = (status, bytes).into_response();
    if let Ok(value) = content_type.parse() {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    response
}

#[derive(Deserialize)]
struct EventsQuery {
    since: u64,
    run: String,
    #[serde(default)]
    wait: u64,
}

/// `GET /events`: the changes to `/cards` after `since` in `run`, waiting up to `wait`
/// seconds for the first. A cursor from another run or older than the log is a 409.
async fn events(
    State(machine): State<Arc<Machine>>,
    axum::extract::Query(query): axum::extract::Query<EventsQuery>,
) -> Response {
    let wait = Duration::from_secs(query.wait.min(server::POLL_WAIT));
    match machine.hub.wait(&query.run, query.since, wait).await {
        Ok(changes) => Json(changes).into_response(),
        Err(resync) => (StatusCode::CONFLICT, Json(resync.body())).into_response(),
    }
}

/// Hold the one-per-user lock, or say which daemon does.
fn lock(home: &Path) -> Result<std::fs::File> {
    let dir = state_dir(home);
    sessions::private_dir(&dir)?;
    let file = sessions::private_append(&dir.join("daemon.lock"))?;
    if file.try_lock().is_err() {
        let pid = running(home)
            .map(|r| r.pid.to_string())
            .unwrap_or_else(|| "?".into());
        anyhow::bail!("a bhai daemon is already running for this user (pid {pid})");
    }
    Ok(file)
}

/// `bhai daemon run`: hold the lock, serve the routes on loopback, and stay up until a
/// signal. Sessions it started keep running when it stops.
pub async fn run(port: Option<u16>, relay: Option<String>) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("bhai daemon needs HOME")?);
    let relay = relay
        .map(|given| crate::relay::address(&given))
        .transpose()?;
    let _lock = lock(&home)?;
    let listener = server::bind(port.unwrap_or(0)).await?;
    let token = server::mint();
    crate::redact::register(&token);
    let running = Running {
        pid: std::process::id(),
        port: listener.local_addr()?.port(),
        token: token.clone(),
        linked: None,
    };
    let path = running_path(&home);
    write_running(&home, &running)?;
    let running = Arc::new(Mutex::new(running));
    let linked_home = home.clone();
    let set_linked = move |relay: Option<String>| {
        let mut running = running.lock().unwrap_or_else(|e| e.into_inner());
        if running.linked != relay {
            running.linked = relay;
            if let Err(e) = write_running(&linked_home, &running) {
                eprintln!("bhai: daemon: could not record the link: {e:#}");
            }
        }
    };
    let shell_path = login_path(std::env::var("SHELL").ok().or_else(user_shell)).await;
    match &shell_path {
        Some(_) => eprintln!("bhai: daemon: sessions get the login shell's PATH"),
        None => eprintln!(
            "bhai: daemon: could not read the login shell's PATH; sessions get this process's"
        ),
    }
    let machine = Machine::with_path(home.clone(), shell_path);
    let cards = tokio::spawn(hub::supervise(
        Arc::clone(&machine.hub),
        Arc::clone(&machine),
    ));
    let local = format!("http://{}", listener.local_addr()?);
    let linked = tokio::spawn(link(
        Arc::clone(&machine),
        relay,
        local,
        token.clone(),
        Arc::new(set_linked),
    ));
    eprintln!(
        "bhai: daemon on http://{} (token in {})",
        listener.local_addr()?,
        path.display()
    );
    let mut signals = shutdown::take_ending(true);
    let result = tokio::select! {
        result = axum::serve(listener, router(Arc::clone(&machine), token)) => result.map_err(Into::into),
        Some(signal) = signals.recv() => {
            eprintln!("bhai: daemon stops on {}", shutdown::name(signal));
            Ok(())
        }
    };
    linked.abort();
    cards.abort();
    let _ = std::fs::remove_file(&path);
    result
}

/// The PATH the user's shell sets up, asked of it once as `-i -l -c` (the way editors
/// read a shell environment): launchd starts the daemon with only the PATH it was
/// installed with, and profiles and rc files may add to it since. None when it cannot be
/// read in time; then sessions get the daemon's own.
async fn login_path(shell: Option<String>) -> Option<String> {
    const MARK: &str = "__bhai_path__";
    let shell = shell.filter(|shell| shell.starts_with('/'))?;
    let output = tokio::process::Command::new(&shell)
        .args(["-i", "-l", "-c"])
        .arg(format!("printf '\\n{MARK}%s\\n' \"$PATH\""))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(5), output)
        .await
        .ok()?
        .ok()?;
    parse_path(&String::from_utf8_lossy(&output.stdout), MARK)
}

/// The marked line's PATH, when it looks like one; rc files may print around it.
fn parse_path(stdout: &str, mark: &str) -> Option<String> {
    let path = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(mark))?;
    (path.contains('/') && !path.contains('\0')).then(|| path.to_string())
}

/// The login shell the user database gives this user.
fn user_shell() -> Option<String> {
    #[allow(unsafe_code)]
    // SAFETY: getpwuid returns null or a record valid until the next call on this thread,
    // and the shell is copied out before returning.
    unsafe {
        let entry = libc::getpwuid(libc::geteuid());
        if entry.is_null() || (*entry).pw_shell.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr((*entry).pw_shell)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// The relay `[remote] relay` names, else `remote_control_relay`, checked.
pub(crate) fn relay_of(config: &Config) -> Option<Result<String>> {
    let given = config
        .remote
        .relay
        .clone()
        .or_else(|| config.remote_control_relay.clone())?;
    Some(crate::relay::address(&given))
}

/// Keep one link to the relay up, dialled again with backoff whenever it drops. The
/// config and the machine key are read again for each attempt, so a changed relay or a
/// rotated key takes effect on the next connection.
async fn link(
    machine: Arc<Machine>,
    given: Option<String>,
    local: String,
    token: String,
    linked: Arc<dyn Fn(Option<String>) + Send + Sync>,
) {
    let client = reqwest::Client::builder()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .build();
    let Ok(client) = client else {
        return;
    };
    let seen = Arc::default();
    let mut backoff = Duration::from_secs(1);
    // Times in a row another daemon of this machine took the link.
    let mut replacements: u32 = 0;
    let mut said = String::new();
    let mut say = |text: String| {
        if text != said {
            eprintln!("bhai: daemon: {text}");
            said = text;
        }
    };
    loop {
        let config = machine.config();
        let relay = match given.clone().map(Ok).or_else(|| relay_of(&config)) {
            None => {
                say("no relay configured ([remote] relay); waiting".into());
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            Some(Err(e)) => {
                say(format!("{e:#}"));
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            Some(Ok(relay)) => relay,
        };
        let key = state_dir(&machine.home).join("control-key.pem");
        let began = Instant::now();
        let result = match crate::relay::Identity::load(&key) {
            Ok(identity) => {
                let about = machine.about();
                let hello = crate::relay::Hello {
                    hostname: about["hostname"].as_str().unwrap_or_default().into(),
                    name: about["name"].as_str().unwrap_or_default().into(),
                    version: about["version"].as_str().unwrap_or_default().into(),
                };
                let up = || {
                    machine.host.set_origin(Some(relay.clone()));
                    linked(Some(relay.clone()));
                };
                let result = crate::relay::carry_daemon(
                    &client,
                    &relay,
                    &identity,
                    &hello,
                    &local,
                    &token,
                    &seen,
                    &machine.host,
                    &machine.hub,
                    &up,
                )
                .await;
                machine.host.set_origin(None);
                linked(None);
                result
            }
            Err(e) => Err(e),
        };
        let replaced = result
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<crate::relay::Replaced>());
        if let Some(replaced) = replaced {
            // Not through `say`: every time, since each one is another daemon taking over.
            if began.elapsed() > Duration::from_secs(10 * 60) {
                replacements = 0;
            }
            replacements += 1;
            let wait = REPLACED_WAIT
                .saturating_mul(1 << (replacements - 1).min(5))
                .min(REPLACED_MAX);
            eprintln!(
                "bhai: daemon: link to {relay} {replaced}; is another bhai daemon running with this machine's key ({})? retrying in {}s",
                key.display(),
                wait.as_secs()
            );
            tokio::time::sleep(wait).await;
            continue;
        }
        match result {
            Ok(()) => say(format!("link to {relay} closed")),
            Err(e) => say(format!("link to {relay}: {e:#}")),
        }
        let lasted = began.elapsed() > Duration::from_secs(60);
        if lasted {
            replacements = 0;
        }
        backoff = match lasted {
            true => Duration::from_secs(1),
            false => (backoff * 2).min(Duration::from_secs(60)),
        };
        tokio::time::sleep(backoff).await;
    }
}

/// The launchd label, and the systemd unit's name.
const LABEL: &str = "bhai.daemon";
const UNIT: &str = "bhai-daemon.service";

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("HOME").context("bhai daemon needs HOME")?,
    ))
}

/// Where the login service's definition goes on this platform.
fn service_path(home: &Path) -> PathBuf {
    match cfg!(target_os = "macos") {
        true => home.join(format!("Library/LaunchAgents/{LABEL}.plist")),
        false => home.join(format!(".config/systemd/user/{UNIT}")),
    }
}

fn log_path(home: &Path) -> PathBuf {
    match cfg!(target_os = "macos") {
        true => home.join("Library/Logs/bhai-daemon.log"),
        false => state_dir(home).join("daemon.log"),
    }
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A LaunchAgent that keeps `program daemon run` up from login. The sessions it starts
/// are their own process groups and outlive it; launchd is told to leave them be.
fn launchd(program: &Path, log: &Path, path: &str) -> String {
    let (program, log, path) = (
        xml(&program.display().to_string()),
        xml(&log.display().to_string()),
        xml(path),
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{program}</string><string>daemon</string><string>run</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>AbandonProcessGroup</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{path}</string></dict>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#
    )
}

/// A systemd user unit for the same. `KillMode=process`, so a restart of the daemon
/// leaves the sessions it started running.
fn systemd(program: &Path, path: &str) -> String {
    let quote = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
    format!(
        "[Unit]\nDescription=bhai machine daemon\n\n[Service]\nExecStart={} daemon run\nRestart=always\nRestartSec=5\nKillMode=process\nEnvironment={}\n\n[Install]\nWantedBy=default.target\n",
        quote(&program.display().to_string()),
        quote(&format!("PATH={path}")),
    )
}

fn run_quietly(program: &str, args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("cannot run {program}"))
}

fn checked(program: &str, args: &[&str]) -> Result<()> {
    let output = run_quietly(program, args)?;
    anyhow::ensure!(
        output.status.success(),
        "{program} {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn uid() -> u32 {
    #[allow(unsafe_code)]
    // SAFETY: getuid has no preconditions.
    unsafe {
        libc::getuid()
    }
}

/// `bhai daemon install`: write the login service for this binary and start it.
pub fn install() -> Result<()> {
    let home = home()?;
    let program = std::env::current_exe()?.canonicalize()?;
    // Sessions it starts get the PATH of the shell that installed it, not launchd's.
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let service = service_path(&home);
    std::fs::create_dir_all(service.parent().context("service path has no parent")?)?;
    let log = log_path(&home);
    std::fs::create_dir_all(log.parent().context("log path has no parent")?)?;
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", uid());
        let target = format!("{domain}/{LABEL}");
        let _ = run_quietly("launchctl", &["bootout", &target]);
        std::fs::write(&service, launchd(&program, &log, &path))?;
        checked(
            "launchctl",
            &["bootstrap", &domain, &service.display().to_string()],
        )?;
    } else {
        std::fs::write(&service, systemd(&program, &path))?;
        checked("systemctl", &["--user", "daemon-reload"])?;
        checked("systemctl", &["--user", "enable", "--now", UNIT])?;
        checked("systemctl", &["--user", "restart", UNIT])?;
    }
    println!(
        "installed {} for {}; it logs to {}",
        service.display(),
        program.display(),
        log.display()
    );
    let config = Config::load_global(Some(&home)).unwrap_or_default();
    if config.remote.roots.is_empty() {
        println!("set [remote] roots in ~/.config/bhai/config.toml to let a phone start sessions");
    }
    if relay_of(&config).is_none() {
        println!("set [remote] relay in ~/.config/bhai/config.toml for it to reach the relay");
    }
    Ok(())
}

/// `bhai daemon uninstall`: stop the login service and remove it. Sessions keep running.
pub fn uninstall() -> Result<()> {
    let home = home()?;
    let service = service_path(&home);
    if cfg!(target_os = "macos") {
        let _ = run_quietly("launchctl", &["bootout", &format!("gui/{}/{LABEL}", uid())]);
    } else {
        let _ = run_quietly("systemctl", &["--user", "disable", "--now", UNIT]);
    }
    match std::fs::remove_file(&service) {
        Ok(()) => println!("removed {}", service.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("no login service was installed")
        }
        Err(e) => return Err(e.into()),
    }
    if !cfg!(target_os = "macos") {
        let _ = run_quietly("systemctl", &["--user", "daemon-reload"]);
    }
    Ok(())
}

/// `bhai daemon status`.
pub fn status() -> Result<()> {
    let home = home()?;
    match running(&home) {
        Some(running) => println!(
            "bhai daemon runs (pid {}) on http://127.0.0.1:{}",
            running.pid, running.port
        ),
        None => println!("bhai daemon is not running"),
    }
    let service = service_path(&home);
    match service.exists() {
        true => println!("login service: {}", service.display()),
        false => println!("login service: not installed (bhai daemon install)"),
    }
    let config = Config::load_global(Some(&home)).unwrap_or_default();
    match relay_of(&config) {
        Some(Ok(relay)) => println!("relay: {relay}"),
        Some(Err(e)) => println!("relay: {e:#}"),
        None => println!("relay: none ([remote] relay)"),
    }
    match config.remote.roots.is_empty() {
        true => println!("roots: none, so a phone cannot start sessions ([remote] roots)"),
        false => println!("roots: {}", config.remote.roots.join(", ")),
    }
    Ok(())
}

/// Make sure a daemon runs, for `--rc`: nothing when one does, the login service when
/// it is installed, else a detached `bhai daemon run` dialling `relay`. Best effort, and
/// skipped when `BHAI_NO_DAEMON` is set.
pub fn ensure(relay: &str) {
    if std::env::var_os("BHAI_NO_DAEMON").is_some() {
        return;
    }
    let Ok(home) = home() else {
        return;
    };
    if running(&home).is_some() {
        return;
    }
    if service_path(&home).exists() {
        let _ = match cfg!(target_os = "macos") {
            true => run_quietly(
                "launchctl",
                &["kickstart", &format!("gui/{}/{LABEL}", uid())],
            ),
            false => run_quietly("systemctl", &["--user", "start", UNIT]),
        };
        return;
    }
    let spawned = (|| -> Result<()> {
        sessions::private_dir(&state_dir(&home))?;
        let log = sessions::private_append(&state_dir(&home).join("daemon.log"))?;
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args(["daemon", "run", "--relay", relay])
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        use std::os::unix::process::CommandExt as _;
        #[allow(unsafe_code)]
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        // Reaped apart, so it is never left a zombie of this session.
        std::thread::spawn(move || child.wait());
        Ok(())
    })();
    if let Err(e) = spawned {
        eprintln!("bhai: could not start the machine daemon: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// home/work/app, home/other, home/work/link -> home/other, home/work/file.
    fn tree() -> (Tree, PathBuf, Vec<PathBuf>) {
        let dir = crate::tools::temp_dir().canonicalize().unwrap();
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("work/app")).unwrap();
        std::fs::create_dir_all(home.join("other")).unwrap();
        std::fs::write(home.join("work/file"), "").unwrap();
        std::os::unix::fs::symlink(home.join("other"), home.join("work/link")).unwrap();
        let roots = roots(&["~/work".into(), "~/missing".into()], &home);
        (Tree(dir), home, roots)
    }

    #[tokio::test]
    async fn sessions_get_the_path_the_login_shell_sets() {
        use std::os::unix::fs::PermissionsExt as _;
        let (tree, _, _) = tree();
        let shell = tree.0.join("shell");
        // An rc file that talks, then the profile's PATH; the args are `-i -l -c <cmd>`.
        std::fs::write(
            &shell,
            "#!/bin/sh\nprintf 'welcome'\nPATH=/opt/tools/bin:/usr/bin\nexport PATH\nexec /bin/sh -c \"$4\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shell = shell.display().to_string();
        assert_eq!(
            login_path(Some(shell)).await.as_deref(),
            Some("/opt/tools/bin:/usr/bin")
        );
        assert_eq!(login_path(Some("relative/sh".into())).await, None);
        assert_eq!(login_path(Some("/nonexistent/sh".into())).await, None);
        assert_eq!(parse_path("no mark here\n", "@"), None);
        assert_eq!(parse_path("@nothing-like-a-path\n", "@"), None);
    }

    #[test]
    fn folders_under_a_root_are_allowed_however_they_are_typed() {
        let (_tree, home, roots) = tree();
        assert_eq!(roots, [home.join("work")]);
        let app = home.join("work/app");
        for typed in [
            app.display().to_string(),
            format!("{}/", app.display()),
            "~/work/app".into(),
            "~/work/app/".into(),
            "~/work".into(),
            format!("{}/./app", home.join("work").display()),
        ] {
            let expected = if typed.ends_with("work") {
                home.join("work")
            } else {
                app.clone()
            };
            assert_eq!(folder(&typed, &roots, &home), Ok(expected), "{typed}");
        }
    }

    #[test]
    fn escapes_are_refused() {
        let (_tree, home, roots) = tree();
        for typed in [
            "~/work/../other",
            "~/work/app/../../other",
            "~/other",
            "~/work/link",
            "~/work/link/",
            "~/work/file",
            "~/work/missing",
            "work/app",
            "~",
            "/",
            "",
        ] {
            assert!(folder(typed, &roots, &home).is_err(), "{typed} allowed");
        }
        let none = folder("~/work/app", &[], &home).unwrap_err();
        assert!(none.contains("[remote] roots"), "{none}");
    }

    async fn daemon(config: &str) -> (Tree, PathBuf, String, String) {
        let dir = crate::tools::temp_dir().canonicalize().unwrap();
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".config/bhai")).unwrap();
        std::fs::create_dir_all(home.join("work/app/.bhai/sessions")).unwrap();
        std::fs::create_dir_all(home.join("work/deep/a/b/c/.bhai/sessions")).unwrap();
        std::fs::write(home.join(".config/bhai/config.toml"), config).unwrap();
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let token = server::mint();
        let machine = Machine::new(home.clone());
        tokio::spawn(axum::serve(listener, router(machine, token.clone())).into_future());
        (Tree(dir), home, base, token)
    }

    #[tokio::test]
    async fn routes_need_the_token_and_refuse_what_a_phone_may_not_do() {
        let (_tree, home, base, token) = daemon("[remote]\nroots = [\"~/work\"]\n").await;
        let http = reqwest::Client::new();
        let get = |path: &str| {
            http.get(format!("{base}{path}"))
                .header(TOKEN_HEADER, &token)
        };
        let post = |path: &str, body: Value| {
            http.post(format!("{base}{path}"))
                .header(TOKEN_HEADER, &token)
                .json(&body)
        };
        let refused = http.get(format!("{base}/sessions")).send().await.unwrap();
        assert_eq!(refused.status(), 403);
        let listed: Value = get("/sessions").send().await.unwrap().json().await.unwrap();
        assert_eq!(listed, json!({ "sessions": [] }));
        let about: Value = get("/info").send().await.unwrap().json().await.unwrap();
        assert_eq!(about["name"], about["hostname"]);
        assert_eq!(about["version"], env!("CARGO_PKG_VERSION"));

        let outside = post("/sessions/new", json!({ "folder": home.join("elsewhere") }));
        let outside = outside.send().await.unwrap();
        assert_eq!(outside.status(), 403);
        let why: Value = outside.json().await.unwrap();
        assert!(why["error"].is_string());
        for body in [
            json!({ "folder": "~/work/app", "mode": "bypass" }),
            json!({ "folder": "~/work/app", "trust": true }),
            json!({ "folder": "~/work/app", "model": "--trust" }),
            json!({ "prompt": "hi" }),
            json!({ "folder": "~/work/app", "mode": "yolo" }),
            json!({ "folder": "~/work/app", "resume": "../x" }),
        ] {
            let status = post("/sessions/new", body.clone())
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(status, 400, "{body}");
        }
        let bad_id = post("/sessions/new", json!({ "folder": "~/work/app" }))
            .header("x-bhai-request-id", "not-a-uuid")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_id.status(), 400);

        let stop = post("/sessions/nobody/stop", json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(stop.status(), 404);
        for path in ["/sessions/nobody/state", "/sessions/nobody/events"] {
            assert_eq!(get(path).send().await.unwrap().status(), 404, "{path}");
        }

        let folders: Value = get("/folders").send().await.unwrap().json().await.unwrap();
        assert_eq!(folders["roots"], json!([home.join("work")]));
        let recent: Vec<&str> = folders["recent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        // deep/a/b/c is four levels down, past where the scan stops.
        assert_eq!(recent, ["app"], "{folders}");

        let missing = post(
            "/sessions/new",
            json!({ "folder": "~/work/app", "resume": "no-such-session" }),
        );
        assert_eq!(missing.send().await.unwrap().status(), 404);
    }

    #[tokio::test]
    async fn saved_sessions_of_a_folder_under_the_roots_newest_first() {
        let (_tree, home, base, token) = daemon("[remote]\nroots = [\"~/work\"]\n").await;
        let dir = home.join("work/app/.bhai/sessions");
        let app = home.join("work/app");
        for (id, text) in [("older", "first ask"), ("newer", "second ask")] {
            let header = sessions::Header::new(id, "general", "m", "medium", &app);
            let mut writer = sessions::Writer::create(&dir, header);
            writer
                .append(&json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}))
                .unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        sessions::write_name(&dir.join("newer/name.json"), "named one").unwrap();
        let http = reqwest::Client::new();
        let get = |folder: &str| {
            let url = url::Url::parse_with_params(&format!("{base}/saved"), [("folder", folder)]);
            http.get(url.unwrap()).header(TOKEN_HEADER, &token).send()
        };
        let listed: Value = get("~/work/app").await.unwrap().json().await.unwrap();
        let rows = listed["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{listed}");
        assert_eq!(rows[0]["id"], "newer");
        assert_eq!(rows[0]["title"], "named one");
        assert_eq!(rows[1]["title"], "first ask");
        assert_eq!(rows[1]["items"], 1);
        assert_eq!(rows[1]["project"], app.display().to_string());
        let updated = rows[0]["updated"].as_str().unwrap();
        assert!(
            chrono::DateTime::parse_from_rfc3339(updated).is_ok(),
            "{updated}"
        );
        assert_eq!(get("/etc").await.unwrap().status(), 403);
        assert_eq!(get("~/work/../..").await.unwrap().status(), 403);
        let none: Value = get("~/work").await.unwrap().json().await.unwrap();
        assert_eq!(none, json!({ "sessions": [] }));
    }

    #[tokio::test]
    async fn without_roots_no_session_starts() {
        let (_tree, _home, base, token) = daemon("").await;
        let refused = reqwest::Client::new()
            .post(format!("{base}/sessions/new"))
            .header(TOKEN_HEADER, &token)
            .json(&json!({ "folder": "~/work/app" }))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 403);
        let why: Value = refused.json().await.unwrap();
        assert!(why["error"].as_str().unwrap().contains("[remote] roots"));
    }

    #[test]
    fn only_plain_names_pass_as_a_model_or_effort() {
        for good in ["gpt-5.5", "ollama:qwen3:8b", "high", "org/model_1"] {
            assert!(plain(good), "{good}");
        }
        for bad in ["", "--trust", "a b", "x;y", &"m".repeat(101)] {
            assert!(!plain(bad), "{bad}");
        }
    }

    #[test]
    fn service_files_run_this_binary_and_leave_sessions_running() {
        let plist = launchd(
            Path::new("/opt/b&b/bhai"),
            Path::new("/Users/u/Library/Logs/bhai-daemon.log"),
            "/usr/bin:/opt/<x>",
        );
        assert!(plist.contains(
            "<string>/opt/b&amp;b/bhai</string><string>daemon</string><string>run</string>"
        ));
        for key in ["RunAtLoad", "KeepAlive", "AbandonProcessGroup"] {
            assert!(plist.contains(&format!("<key>{key}</key><true/>")), "{key}");
        }
        assert!(plist.contains("<string>/usr/bin:/opt/&lt;x&gt;</string>"));
        if Path::new("/usr/bin/plutil").exists() {
            let dir = crate::tools::temp_dir();
            let file = dir.join("bhai.daemon.plist");
            std::fs::write(&file, &plist).unwrap();
            let lint = std::process::Command::new("/usr/bin/plutil")
                .arg("-lint")
                .arg(&file)
                .output()
                .unwrap();
            assert!(
                lint.status.success(),
                "{}",
                String::from_utf8_lossy(&lint.stdout)
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
        let unit = systemd(Path::new("/home/u/.cargo/bin/bhai"), "/usr/bin:/a b");
        assert!(unit.contains("ExecStart=\"/home/u/.cargo/bin/bhai\" daemon run\n"));
        assert!(unit.contains("KillMode=process\n"));
        assert!(unit.contains("Restart=always\n"));
        assert!(unit.contains("Environment=\"PATH=/usr/bin:/a b\"\n"));
    }
}
