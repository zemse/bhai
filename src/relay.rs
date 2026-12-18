//! Remote control over an outbound laptop connection to a trusted relay.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Extension, Path as RoutePath, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use futures_util::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as ClientMessage;

use crate::{server, session::Session};

const LIMIT: usize = 16 * 1024 * 1024;
/// A body other than an upload.
const SMALL: usize = 1024 * 1024;
/// One wire message: a body of up to [`LIMIT`] in base64, and the JSON around it.
const WIRE_LIMIT: usize = LIMIT / 3 * 4 + 64 * 1024;
/// How long a controller waits on a session start, which may take a minute.
const START_WAIT: Duration = Duration::from_secs(90);
const CAPACITY: usize = 4096;
/// Outstanding challenges from one address.
const NONCES_PER_ADDRESS: usize = 16;
/// Pairing calls one address may make a minute; they need no grant.
const PAIRS_PER_ADDRESS: usize = 20;
/// Live grants from one address, and for one machine; past them the oldest goes.
const GRANTS_PER_ADDRESS: usize = 64;
const GRANTS_PER_MACHINE: usize = 64;
/// Session links one machine may hold open.
const LINKS_PER_MACHINE: usize = 64;
/// Requests waiting on laptops, in all and for one machine.
const REQUESTS: usize = 256;
const REQUESTS_PER_MACHINE: usize = 16;
/// The body of one note: its sealed bytes in base64, and the JSON around them.
const NOTE_BODY: usize = 8192;
/// End-to-end requests one paired device may have in flight.
const REQUESTS_PER_DEVICE: usize = 8;
const AUTH_TTL: Duration = Duration::from_secs(12 * 60 * 60);
const NONCE_TTL: Duration = Duration::from_secs(60);
/// How often what the machines last said is written under `--data`.
const SEEN_EVERY: Duration = Duration::from_secs(60);
/// What the page at `/` may load: its own script, style and images, a QR photo it
/// decodes itself, and requests to this origin. Nothing inline, so text that reached
/// the page as markup would not run.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const HEARTBEAT: Duration = Duration::from_secs(5);
const DEAD: Duration = Duration::from_secs(20);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn failure(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

/// A refusal, before it is answered as a [`failure`].
type Refused = (StatusCode, &'static str);

fn refused((status, message): Refused) -> Response {
    failure(status, message)
}

/// The permanent machine key never leaves the laptop except through explicit pairing.
pub struct Identity {
    key: rcgen::KeyPair,
}

impl Identity {
    pub fn load(path: &Path) -> Result<Self> {
        use std::io::{Read as _, Write as _};
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        if !path.exists() {
            let parent = path
                .parent()
                .context("control key needs a parent directory")?;
            std::fs::create_dir_all(parent)?;
            let key = rcgen::KeyPair::generate()?;
            let temporary = parent.join(format!(".control-{}.tmp", server::mint()));
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temporary)?;
            let result = (|| -> Result<()> {
                file.write_all(key.serialize_pem().as_bytes())?;
                file.sync_all()?;
                match std::fs::hard_link(&temporary, path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                    Err(error) => Err(error.into()),
                }
            })();
            let _ = std::fs::remove_file(&temporary);
            result?;
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            bail!(
                "{} must be a regular file readable only by you (chmod 600)",
                path.display()
            );
        }
        let mut pem = String::new();
        file.read_to_string(&mut pem)?;
        let key = rcgen::KeyPair::from_pem(&pem).context("cannot read the machine control key")?;
        if key.algorithm() != &rcgen::PKCS_ECDSA_P256_SHA256 {
            bail!("the machine control key must be ECDSA P-256");
        }
        crate::redact::register(&pem);
        crate::redact::register(&B64.encode(key.serialized_der()));
        Ok(Self { key })
    }

    pub fn machine() -> Result<Self> {
        Self::load(&machine_path()?)
    }

    /// Replace the machine key with a freshly generated one and return it. Every device
    /// paired with the old key is cut off and must pair again, which is the point: it
    /// revokes them. The write is atomic, so a crash leaves either the old key or the new.
    pub fn rotate() -> Result<Self> {
        let path = machine_path()?;
        Self::rotate_at(&path)
    }

    fn rotate_at(path: &Path) -> Result<Self> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let parent = path
            .parent()
            .context("control key needs a parent directory")?;
        std::fs::create_dir_all(parent)?;
        let key = rcgen::KeyPair::generate()?;
        let temporary = parent.join(format!(".control-{}.tmp", server::mint()));
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        let result = (|| -> Result<()> {
            file.write_all(key.serialize_pem().as_bytes())?;
            file.sync_all()?;
            // Atomic replace: readers see the whole old file or the whole new one.
            std::fs::rename(&temporary, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result?;
        Self::load(path)
    }

    /// The key for signing end-to-end messages, as 64-byte `r || s` signatures.
    pub fn signing_key(&self) -> Result<crate::e2e::SigningKey> {
        crate::e2e::SigningKey::from_pkcs8(&self.key.serialize_der())
    }

    /// The public key, uncompressed: 65 bytes.
    pub fn public(&self) -> Vec<u8> {
        self.key.public_key_raw().to_vec()
    }

    /// The machine id the relay knows this key by.
    pub fn id(&self) -> String {
        crate::e2e::machine_id(&self.public())
    }

    pub fn pairing(&self, relay: &str) -> String {
        json!({"v":1,"relay":relay,"key":B64.encode(self.key.serialized_der())}).to_string()
    }

    /// The legacy pairing QR, which carries this private key; refused once
    /// `[remote] legacy_controller` is off.
    pub fn qr(&self, relay: &str) -> Result<Vec<String>> {
        let home = machine_path()?
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .context("remote control needs HOME")?;
        if !legacy_controller(&home) {
            bail!(
                "pairing by machine key is off ([remote] legacy_controller = false); pair a phone with `bhai pair`"
            );
        }
        qr(&self.pairing(relay))
    }
}

/// Whether a phone holding the machine key may still control this machine:
/// `[remote] legacy_controller`, on unless the global config turns it off. A config that
/// cannot be read leaves it at that default.
pub fn legacy_controller(home: &Path) -> bool {
    crate::config::Config::load_global(Some(home)).map_or(true, |c| c.remote.legacy_controller)
}

/// What a machine answers a plain controller request with once the legacy path is off.
const LEGACY_OFF: &str = "controlling this machine with its key is off ([remote] legacy_controller = false): pair this phone with `bhai pair`";

/// `text` as a terminal QR code, two modules to a character, with a four-module quiet
/// zone.
pub fn qr(text: &str) -> Result<Vec<String>> {
    let qr = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium)
        .map_err(|_| anyhow::anyhow!("relay address is too long for the pairing QR"))?;
    let mut rows = Vec::new();
    for y in (-4..qr.size() + 4).step_by(2) {
        let row = (-4..qr.size() + 4)
            .map(|x| match (qr.get_module(x, y), qr.get_module(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            })
            .collect();
        rows.push(row);
    }
    Ok(rows)
}

impl Identity {
    /// Sign the relay's challenge as `role`; with `origin`, the relay's origin too, as
    /// `bhai-rc-v2`, else as the older `bhai-rc-v1` a relay from before it checks.
    fn auth(&self, nonce: String, role: &str, origin: Option<&str>) -> Result<Auth> {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let key = provider.key_provider.load_private_key(
            rustls::pki_types::PrivatePkcs8KeyDer::from(self.key.serialize_der()).into(),
        )?;
        let signer = key
            .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
            .context("control key cannot sign ECDSA P-256")?;
        let message = match origin {
            Some(origin) => challenge_v2(origin, role, &nonce),
            None => challenge(role, &nonce),
        };
        let signature = signer.sign(message.as_bytes())?;
        Ok(Auth {
            nonce,
            role: role.to_string(),
            origin: origin.map(str::to_string),
            public_key: B64.encode(self.key.public_key_raw()),
            signature: B64.encode(signature),
            certificate: None,
        })
    }
}

/// Where the permanent machine key lives.
fn machine_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("remote control needs HOME")?;
    Ok(PathBuf::from(home).join(".bhai/control-key.pem"))
}

/// HTTPS by default; plaintext is only permitted on loopback for offline tests/tunnels.
pub fn address(given: &str) -> Result<String> {
    let text = if given.contains("://") {
        given.to_string()
    } else {
        format!("https://{given}")
    };
    let url = url::Url::parse(&text).context("invalid relay address")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        bail!("the relay address must be an origin, without credentials, path, query or fragment");
    }
    match (url.scheme(), url.host_str()) {
        ("https", Some(_)) | ("http", Some("127.0.0.1" | "localhost" | "[::1]")) => {}
        _ => bail!("remote control requires HTTPS (HTTP is only allowed on loopback)"),
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn challenge(role: &str, nonce: &str) -> String {
    format!("bhai-rc-v1\n{role}\n{nonce}")
}

/// The challenge with the relay's origin in it, so a login signed for one relay is no
/// good at another that passes the challenge along.
fn challenge_v2(origin: &str, role: &str, nonce: &str) -> String {
    format!("bhai-rc-v2\n{origin}\n{role}\n{nonce}")
}

#[derive(Serialize, Deserialize)]
struct Auth {
    nonce: String,
    role: String,
    /// The relay's origin the caller signed, for `bhai-rc-v2`; absent for `bhai-rc-v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    public_key: String,
    signature: String,
    /// For `device`: the machine's certificate of the key that signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    certificate: Option<crate::e2e::Certificate>,
}

/// The origin this relay is reached at: `Host`, under the scheme a loopback proxy says
/// in `X-Forwarded-Proto`, else `http`.
#[derive(Clone, Debug, PartialEq)]
struct Reached(Option<String>);

fn reached(peer: Option<std::net::SocketAddr>, headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    if host.is_empty() || host.contains(['/', '@', ' ']) {
        return None;
    }
    let proxied = peer.is_none_or(|peer| peer.ip().is_loopback());
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .filter(|scheme| proxied && matches!(*scheme, "http" | "https"))
        .unwrap_or("http");
    Some(format!("{scheme}://{}", host.to_ascii_lowercase()))
}

#[derive(Clone)]
struct Grant {
    machine: String,
    role: String,
    /// The device a `device` grant is for.
    device: Option<String>,
    expires: Instant,
    /// Where the login came from.
    address: IpAddr,
}

#[derive(Default)]
struct Hub {
    nonces: Mutex<HashMap<String, (Instant, IpAddr)>>,
    grants: Mutex<HashMap<String, Grant>>,
    sessions: Mutex<HashMap<(String, String), Arc<Link>>>,
    /// Each machine's daemon, by machine id: at most one, the newest.
    daemons: Mutex<HashMap<String, Arc<Daemon>>>,
    requests: Mutex<Requests>,
    /// Pairing calls by address, in the minute since each one's first.
    pairs: Mutex<HashMap<IpAddr, (Instant, usize)>>,
    /// What devices registered, and the way to tell them.
    push: crate::push::Sender,
    /// Shown everything carried between phones and machines, for a test.
    tap: Option<Tap>,
}

/// What a relay is shown of each request and reply it carries down a machine's link:
/// the route and the decoded bodies.
pub type Tap = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Requests in flight, in all and by machine.
#[derive(Default)]
struct Requests {
    total: usize,
    machines: HashMap<String, usize>,
}

/// Where a request came from: the peer, or behind a proxy on loopback (Caddy), the
/// address that proxy appended last to `X-Forwarded-For`. Earlier entries are whatever
/// the client sent, so they are never read.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Client(IpAddr);

fn client(peer: Option<std::net::SocketAddr>, headers: &HeaderMap) -> IpAddr {
    let peer = peer.map_or(IpAddr::from([127, 0, 0, 1]), |peer| peer.ip());
    if !peer.is_loopback() {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .and_then(|last| last.trim().parse().ok())
        .unwrap_or(peer)
}

/// A machine daemon's link, and what it said of itself when it connected.
struct Daemon {
    link: Arc<Link>,
    hello: Hello,
    /// Where it logged in from.
    address: IpAddr,
}

/// The close code a link gets when a newer one for the same machine takes its place.
pub(crate) const REPLACED: u16 = 4001;

/// A daemon link closed because another daemon of the same machine linked after it.
#[derive(Debug)]
pub(crate) struct Replaced(pub String);

impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "replaced by another daemon for this machine: {}", self.0)
    }
}

impl std::error::Error for Replaced {}

/// The first frame a daemon sends on its link.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Hello {
    pub hostname: String,
    pub name: String,
    pub version: String,
}

impl Hello {
    fn valid(&self) -> bool {
        [&self.hostname, &self.name, &self.version]
            .iter()
            .all(|field| field.len() <= 256)
    }
}

struct Permit(Arc<Hub>, String);

impl Drop for Permit {
    fn drop(&mut self) {
        let mut requests = lock(&self.0.requests);
        requests.total -= 1;
        if let Some(count) = requests.machines.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                requests.machines.remove(&self.1);
            }
        }
    }
}

/// A place among the requests in flight for `machine`, if there is room.
fn permit(hub: &Arc<Hub>, machine: &str) -> Result<Permit, Refused> {
    permit_up_to(hub, machine, REQUESTS_PER_MACHINE)
}

/// A place among the requests in flight for `key`, of which it may hold `cap`.
fn permit_up_to(hub: &Arc<Hub>, machine: &str, cap: usize) -> Result<Permit, Refused> {
    let mut requests = lock(&hub.requests);
    let mine = requests.machines.get(machine).copied().unwrap_or(0);
    if requests.total >= REQUESTS || mine >= cap {
        return Err((StatusCode::TOO_MANY_REQUESTS, "relay is busy"));
    }
    requests.total += 1;
    *requests.machines.entry(machine.to_string()).or_default() += 1;
    Ok(Permit(Arc::clone(hub), machine.to_string()))
}

struct Link {
    generation: String,
    title: String,
    project: String,
    sender: mpsc::Sender<WireRequest>,
    pending: Mutex<HashMap<String, oneshot::Sender<WireReply>>>,
    /// Told when a newer link for the same key takes this one's place.
    closed: tokio::sync::Notify,
    /// Why it was closed, sent to the far end in the close frame.
    replaced: Mutex<Option<String>>,
    tap: Option<Tap>,
}

impl Link {
    fn new(
        title: String,
        project: String,
        sender: mpsc::Sender<WireRequest>,
        tap: Option<Tap>,
    ) -> Self {
        Self {
            generation: server::mint(),
            title,
            project,
            sender,
            pending: Mutex::new(HashMap::new()),
            closed: tokio::sync::Notify::new(),
            replaced: Mutex::new(None),
            tap,
        }
    }

    /// Send `request` down the link and wait up to `wait` for its reply.
    async fn ask(&self, request: WireRequest, wait: Duration) -> Result<WireReply, Refused> {
        if let Some(tap) = &self.tap {
            tap(request.path.as_bytes());
            tap(&B64.decode(&request.body).unwrap_or_default());
        }
        let id = request.id.clone();
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = lock(&self.pending);
            if pending.len() >= 32 || pending.contains_key(&id) {
                return Err((
                    StatusCode::CONFLICT,
                    "request is already pending or the laptop is busy",
                ));
            }
            pending.insert(id.clone(), sender);
        }
        let response = async {
            self.sender.send(request).await.ok()?;
            receiver.await.ok()
        };
        let result = tokio::time::timeout(wait, response).await;
        lock(&self.pending).remove(&id);
        match result {
            Ok(Some(reply)) => {
                if let Some(tap) = &self.tap {
                    tap(&B64.decode(&reply.body).unwrap_or_default());
                }
                Ok(reply)
            }
            _ => Err((
                StatusCode::GATEWAY_TIMEOUT,
                "laptop disconnected or response timed out; check session state before retrying",
            )),
        }
    }
}

/// A reply from the laptop as the controller gets it.
fn relayed(reply: WireReply) -> Response {
    let Ok(body) = B64.decode(&reply.body) else {
        return failure(StatusCode::BAD_GATEWAY, "bad laptop response");
    };
    // What a machine answers is not trusted: no informational or upgrade statuses, and no
    // type a browser would render as a page on the relay's origin.
    let status = StatusCode::from_u16(reply.status)
        .ok()
        .filter(|status| (200..=599).contains(&status.as_u16()))
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = (status, body).into_response();
    let kind = reply.content_type.to_ascii_lowercase();
    let essence = kind.split(';').next().unwrap_or_default().trim();
    let safe = matches!(
        essence,
        "application/json" | "text/plain" | "application/octet-stream" | "text/event-stream"
    ) || (essence.starts_with("image/") && essence != "image/svg+xml");
    let content_type = if safe {
        reply.content_type.parse().ok()
    } else {
        Some(header::HeaderValue::from_static("application/octet-stream"))
    };
    if let Some(content_type) = content_type {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
    }
    response
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct WireRequest {
    id: String,
    method: String,
    path: String,
    body: String,
    content_type: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct WireReply {
    id: String,
    status: u16,
    body: String,
    content_type: String,
}

impl WireReply {
    fn error(id: String, status: u16, message: &str) -> Self {
        Self {
            id,
            status,
            body: B64.encode(json!({"error":message}).to_string()),
            content_type: "application/json".into(),
        }
    }
}

/// `bhai relay`: where it listens, what it keeps and how it sends pushes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub bind: std::net::SocketAddr,
    /// `--data`: where device records are kept. Without it they live in memory.
    pub data: Option<PathBuf>,
    /// The `--apns-*` flags. Without them no pushes are sent.
    pub apns: Option<crate::apns::Config>,
}

impl Options {
    pub fn at(bind: std::net::SocketAddr) -> Self {
        Self {
            bind,
            data: None,
            apns: None,
        }
    }
}

/// The public listener should sit behind a TLS-terminating reverse proxy.
pub async fn serve(options: Options) -> Result<()> {
    let store = match &options.data {
        Some(dir) => crate::store::Store::open(dir)?,
        None => crate::store::Store::default(),
    };
    let apns = options
        .apns
        .as_ref()
        .map(crate::apns::Client::load)
        .transpose()?;
    let listener = tokio::net::TcpListener::bind(options.bind).await?;
    eprintln!(
        "bhai: relay on {} (put HTTPS in front of this listener)",
        listener.local_addr()?
    );
    match &options.data {
        Some(dir) => eprintln!(
            "bhai: relay keeps {} device records and the notes of {} devices in {}",
            store.len(),
            store.noted(),
            dir.display()
        ),
        None => eprintln!("bhai: relay keeps device records in memory only (no --data)"),
    }
    match &apns {
        Some(apns) => eprintln!("bhai: relay sends pushes as {}", apns.describe()),
        None => eprintln!("bhai: relay sends no pushes (no --apns-key)"),
    }
    let store = Arc::new(store);
    if options.data.is_some() {
        tokio::spawn(keep_seen(Arc::clone(&store)));
    }
    let hub = Hub {
        push: crate::push::Sender::new(store, apns),
        ..Hub::default()
    };
    axum::serve(
        listener,
        router(Arc::new(hub)).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// Write when each machine was last there, once every [`SEEN_EVERY`] rather than at
/// each frame of each machine.
async fn keep_seen(store: Arc<crate::store::Store>) {
    let mut every = tokio::time::interval(SEEN_EVERY);
    every.tick().await;
    loop {
        every.tick().await;
        let store = Arc::clone(&store);
        match tokio::task::spawn_blocking(move || store.flush()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("bhai: relay could not keep a machine record: {error:#}"),
            Err(_) => eprintln!("bhai: relay could not keep a machine record"),
        }
    }
}

/// A relay on `listener`, showing `tap` what it carries; for a test that checks what a
/// relay sees.
#[doc(hidden)]
pub async fn serve_on(listener: tokio::net::TcpListener, tap: Option<Tap>) -> Result<()> {
    let app = router(Arc::new(Hub {
        tap,
        ..Hub::default()
    }));
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/", get(index))
        .route(
            "/static/jsQR.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../assets/vendor/jsQR.js"),
                )
            }),
        )
        .route(
            "/static/jsQR.LICENSE",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    include_str!("../assets/vendor/jsQR.LICENSE"),
                )
            }),
        )
        .route(
            "/static/remote.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../assets/remote.js"),
                )
            }),
        )
        .route(
            "/static/remote.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../assets/remote.css"),
                )
            }),
        )
        .route("/health", get(|| async { Json(json!({"ok":true})) }))
        .route("/api/challenge", get(nonce))
        .route(
            "/api/auth",
            post(authenticate).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/api/sessions", get(list).post(create))
        .route("/api/sessions/{session}/{*path}", get(proxy).post(proxy))
        .route("/api/folders", get(folders))
        .route("/api/saved", get(saved))
        .route(
            "/api/pair/{machine}",
            post(pair).layer(DefaultBodyLimit::max(4096)),
        )
        .route("/api/pair/{machine}/{pairing}", get(paired))
        .route("/api/e2e", post(e2e))
        .route(
            "/api/device/push",
            get(device_push)
                .post(register_push)
                .layer(DefaultBodyLimit::max(4096)),
        )
        .route("/api/device/push/test", post(test_push))
        .route(
            "/api/device/mode",
            get(device_mode)
                .post(set_mode)
                .layer(DefaultBodyLimit::max(4096)),
        )
        .route("/api/device/machines", get(device_machines))
        .route(
            "/api/device/notes",
            get(device_notes)
                .post(keep_note)
                .delete(drop_note)
                .layer(DefaultBodyLimit::max(NOTE_BODY)),
        )
        .route("/connect", get(connect))
        .route("/daemon", get(attach_daemon))
        // Uploads are read by the handler after the grant is checked, not by this limit.
        .layer(DefaultBodyLimit::max(SMALL))
        .layer(axum::middleware::from_fn(security))
        .with_state(hub)
}

async fn index() -> Response {
    Html(include_str!("../assets/remote.html")).into_response()
}

async fn security(mut request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0);
    let address = client(peer, request.headers());
    let origin = reached(peer, request.headers());
    request.extensions_mut().insert(Client(address));
    request.extensions_mut().insert(Reached(origin));
    // Browser requests are same-origin. Native laptop requests have no Origin.
    if let Some(origin) = request.headers().get(header::ORIGIN) {
        let valid = origin
            .to_str()
            .ok()
            .and_then(|origin| url::Url::parse(origin).ok())
            .is_some_and(|origin| {
                let authority =
                    origin[url::Position::BeforeHost..url::Position::AfterPort].to_string();
                request
                    .headers()
                    .get(header::HOST)
                    .and_then(|host| host.to_str().ok())
                    == Some(authority.as_str())
                    && matches!(origin.scheme(), "http" | "https")
            });
        if !valid {
            return failure(StatusCode::FORBIDDEN, "cross-origin requests are refused");
        }
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert("referrer-policy", "no-referrer".parse().unwrap());
    headers.insert(header::CONTENT_SECURITY_POLICY, CSP.parse().unwrap());
    response
}

async fn nonce(
    State(hub): State<Arc<Hub>>,
    Extension(Client(address)): Extension<Client>,
) -> Response {
    let now = Instant::now();
    let mut nonces = lock(&hub.nonces);
    nonces.retain(|_, (expires, _)| *expires > now);
    let theirs = nonces.values().filter(|(_, from)| *from == address).count();
    if nonces.len() >= CAPACITY || theirs >= NONCES_PER_ADDRESS {
        return failure(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts",
        );
    }
    let nonce = format!("{}{}", server::mint(), server::mint());
    nonces.insert(nonce.clone(), (now + NONCE_TTL, address));
    Json(json!({"nonce":nonce})).into_response()
}

async fn authenticate(
    State(hub): State<Arc<Hub>>,
    Extension(Client(address)): Extension<Client>,
    Extension(Reached(origin)): Extension<Reached>,
    Json(auth): Json<Auth>,
) -> Response {
    let now = Instant::now();
    let expires = lock(&hub.nonces).remove(&auth.nonce);
    if expires.is_none_or(|(expires, _)| expires <= now)
        || !matches!(auth.role.as_str(), "laptop" | "controller" | "device")
    {
        return failure(StatusCode::UNAUTHORIZED, "expired or invalid challenge");
    }
    if auth.origin.is_some() && auth.origin != origin {
        return failure(StatusCode::UNAUTHORIZED, "signed for another relay");
    }
    // A device key is only ever a device: never the machine's links, never a plain
    // controller. The machine key is never a device.
    if (auth.role == "device") != auth.certificate.is_some() {
        return failure(
            StatusCode::UNAUTHORIZED,
            "a device logs in as device, with its certificate, and only a device does",
        );
    }
    let (machine, device) = match &auth.certificate {
        Some(certificate) => match verified_device(&auth, certificate) {
            Some(machine) => (machine, Some(certificate.device.clone())),
            None => return failure(StatusCode::UNAUTHORIZED, "invalid signature or certificate"),
        },
        None => match verified(&auth) {
            Some(machine) => (machine, None),
            None => return failure(StatusCode::UNAUTHORIZED, "invalid signature"),
        },
    };
    let token = format!("{}{}", server::mint(), server::mint());
    let mut grants = lock(&hub.grants);
    grants.retain(|_, grant| grant.expires > now);
    // Past a cap the oldest grant goes rather than the new login: whoever holds the key
    // can always get in, and an address or a machine never holds more than its share.
    for (cap, matches) in [
        (
            GRANTS_PER_MACHINE,
            &(|g: &Grant| g.machine == machine) as &dyn Fn(&Grant) -> bool,
        ),
        (GRANTS_PER_ADDRESS, &|g: &Grant| g.address == address),
    ] {
        while grants.values().filter(|g| matches(g)).count() >= cap {
            let oldest = grants
                .iter()
                .filter(|(_, g)| matches(g))
                .min_by_key(|(_, g)| g.expires)
                .map(|(token, _)| token.clone());
            match oldest {
                Some(token) => grants.remove(&token),
                None => break,
            };
        }
    }
    if grants.len() >= CAPACITY {
        return failure(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authenticated connections",
        );
    }
    grants.insert(
        token.clone(),
        Grant {
            machine: machine.clone(),
            role: auth.role,
            device,
            expires: now + AUTH_TTL,
            address,
        },
    );
    Json(json!({"token":token,"machine":machine})).into_response()
}

/// The machine a device login is for, when its certificate holds and its key signed the
/// `bhai-rc-v2` challenge as 64 bytes `r || s`. The certificate names the machine's key,
/// whose hash is the machine id, so the relay needs no list of devices; whether the
/// device is still paired is the machine's to say, at every handshake.
fn verified_device(auth: &Auth, certificate: &crate::e2e::Certificate) -> Option<String> {
    let origin = auth.origin.as_deref()?;
    let key = certificate.verify()?;
    let public = B64.decode(&auth.public_key).ok()?;
    let signature = B64.decode(&auth.signature).ok()?;
    let message = challenge_v2(origin, &auth.role, &auth.nonce);
    (public == key && crate::e2e::verify(&key, message.as_bytes(), &signature))
        .then(|| certificate.machine.clone())
}

fn verified(auth: &Auth) -> Option<String> {
    let public = B64.decode(&auth.public_key).ok()?;
    let signature = B64.decode(&auth.signature).ok()?;
    if public.len() != 65 || public[0] != 4 || signature.len() > 80 {
        return None;
    }
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let message = match &auth.origin {
        Some(origin) => challenge_v2(origin, &auth.role, &auth.nonce),
        None => challenge(&auth.role, &auth.nonce),
    };
    // Only ECDSA P-256 with SHA-256, what `Identity::auth` signs with, not whatever else
    // the provider can verify.
    use rustls::pki_types::alg_id;
    let valid = provider
        .signature_verification_algorithms
        .all
        .iter()
        .filter(|algorithm| {
            algorithm.public_key_alg_id() == alg_id::ECDSA_P256
                && algorithm.signature_alg_id() == alg_id::ECDSA_SHA256
        })
        .any(|algorithm| {
            algorithm
                .verify_signature(&public, message.as_bytes(), &signature)
                .is_ok()
        });
    valid.then(|| format!("{:x}", Sha256::digest(&public)))
}

/// A controller's grant, or the refusal: a device's grant is good only end to end.
fn controller(hub: &Hub, headers: &HeaderMap) -> Result<Grant, Refused> {
    if let Some(grant) = authorized(hub, headers, "controller") {
        return Ok(grant);
    }
    if authorized(hub, headers, "device").is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            "a paired device speaks end to end only: POST /api/e2e",
        ));
    }
    Err((StatusCode::UNAUTHORIZED, "authenticate again"))
}

fn authorized(hub: &Hub, headers: &HeaderMap, role: &str) -> Option<Grant> {
    let token = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    let grant = lock(&hub.grants).get(token)?.clone();
    (grant.role == role && grant.expires > Instant::now()).then_some(grant)
}

/// A request for a laptop, under a fresh id unless `id` is given.
fn wire(
    id: Option<String>,
    method: &str,
    path: String,
    body: &[u8],
    content_type: &str,
) -> WireRequest {
    WireRequest {
        id: id.unwrap_or_else(server::mint),
        method: method.to_string(),
        path,
        body: B64.encode(body),
        content_type: content_type.to_string(),
    }
}

/// A body read once the caller is known, no larger than `limit`.
async fn body(body: axum::body::Body, limit: usize) -> Result<Bytes, Refused> {
    axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "request too large"))
}

/// The caller's `x-bhai-request-id`, a UUID; one is minted when `required` is false.
fn request_id(headers: &HeaderMap, required: bool) -> Result<String, Refused> {
    let given = headers
        .get("x-bhai-request-id")
        .and_then(|h| h.to_str().ok())
        .filter(|id| !id.is_empty());
    let id = match given {
        Some(id) => id.to_string(),
        None if !required => server::mint(),
        None => {
            return Err((StatusCode::BAD_REQUEST, "x-bhai-request-id is required"));
        }
    };
    match uuid::Uuid::parse_str(&id) {
        Ok(_) => Ok(id),
        Err(_) => Err((StatusCode::BAD_REQUEST, "request id must be a UUID")),
    }
}

fn daemon_of(hub: &Hub, machine: &str) -> Result<Arc<Daemon>, Refused> {
    lock(&hub.daemons)
        .get(machine)
        .cloned()
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, "machine daemon is offline"))
}

/// The machine's sessions: each one's own link, and what its daemon lists, the session's
/// link winning where both have one.
async fn list(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let grant = match controller(&hub, &headers) {
        Ok(grant) => grant,
        Err(why) => return refused(why),
    };
    let mut rows: std::collections::BTreeMap<String, Value> = lock(&hub.sessions)
        .iter()
        .filter(|((machine, _), _)| *machine == grant.machine)
        .map(|((_, id), link)| {
            let row = json!({
                "id": id, "title": link.title, "project": link.project, "connected": true,
                "working": false, "attached": false, "via": "session",
            });
            (id.clone(), row)
        })
        .collect();
    let _permit = match permit(&hub, &grant.machine) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    let daemon = lock(&hub.daemons).get(&grant.machine).cloned();
    let about = match daemon {
        None => Value::Null,
        Some(daemon) => {
            let request = wire(None, "GET", "/sessions".into(), b"", "application/json");
            let listed = daemon
                .link
                .ask(request, Duration::from_secs(10))
                .await
                .ok()
                .filter(|reply| reply.status == 200)
                .and_then(|reply| B64.decode(&reply.body).ok())
                .and_then(|body| serde_json::from_slice::<Value>(&body).ok());
            let listed = listed
                .as_ref()
                .and_then(|listed| listed["sessions"].as_array())
                .cloned()
                .unwrap_or_default();
            for row in listed {
                let Some(id) = row["id"].as_str().filter(|id| crate::peers::valid_id(id)) else {
                    continue;
                };
                let (working, attached) = (row["working"].as_bool(), row["attached"].as_bool());
                match rows.get_mut(id) {
                    Some(own) => {
                        own["working"] = json!(working.unwrap_or(false));
                        own["attached"] = json!(attached.unwrap_or(false));
                    }
                    None => {
                        let text = |key: &str, cap: usize| {
                            row[key]
                                .as_str()
                                .map(|t| t.chars().take(cap).collect::<String>())
                        };
                        rows.insert(
                            id.to_string(),
                            json!({
                                "id": id,
                                "title": text("title", 1024).unwrap_or_else(|| "bhai".into()),
                                "project": text("project", 4096).unwrap_or_default(),
                                "connected": true,
                                "working": working.unwrap_or(false),
                                "attached": attached.unwrap_or(false),
                                "via": "daemon",
                            }),
                        );
                    }
                }
            }
            json!({
                "online": true,
                "hostname": daemon.hello.hostname,
                "name": daemon.hello.name,
                "version": daemon.hello.version,
            })
        }
    };
    let rows: Vec<Value> = rows.into_values().collect();
    Json(json!({"sessions": rows, "daemon": about})).into_response()
}

/// `POST /api/sessions`: start a session on the machine, through its daemon.
async fn create(State(hub): State<Arc<Hub>>, request: axum::extract::Request) -> Response {
    let grant = match controller(&hub, request.headers()) {
        Ok(grant) => grant,
        Err(why) => return refused(why),
    };
    let id = match request_id(request.headers(), true) {
        Ok(id) => id,
        Err(why) => return refused(why),
    };
    let _permit = match permit(&hub, &grant.machine) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    let daemon = match daemon_of(&hub, &grant.machine) {
        Ok(daemon) => daemon,
        Err(why) => return refused(why),
    };
    let bytes = match body(request.into_body(), SMALL).await {
        Ok(bytes) => bytes,
        Err(why) => return refused(why),
    };
    let request = wire(
        Some(id),
        "POST",
        "/sessions/new".into(),
        &bytes,
        "application/json",
    );
    match daemon.link.ask(request, START_WAIT).await {
        Ok(reply) => relayed(reply),
        Err(why) => refused(why),
    }
}

/// `GET /api/folders`: where the daemon may start sessions.
async fn folders(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let grant = match controller(&hub, &headers) {
        Ok(grant) => grant,
        Err(why) => return refused(why),
    };
    let daemon = match daemon_of(&hub, &grant.machine) {
        Ok(daemon) => daemon,
        Err(why) => return refused(why),
    };
    let _permit = match permit(&hub, &grant.machine) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    let request = wire(None, "GET", "/folders".into(), b"", "application/json");
    match daemon.link.ask(request, Duration::from_secs(15)).await {
        Ok(reply) => relayed(reply),
        Err(why) => refused(why),
    }
}

/// `GET /api/saved?folder=...`: the daemon's saved sessions of one folder under its
/// roots.
async fn saved(State(hub): State<Arc<Hub>>, request: axum::extract::Request) -> Response {
    let grant = match controller(&hub, request.headers()) {
        Ok(grant) => grant,
        Err(why) => return refused(why),
    };
    let Some(folder) = url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
        .find(|(key, _)| key == "folder")
        .map(|(_, value)| value.into_owned())
        .filter(|folder| !folder.is_empty() && folder.len() <= 4096)
    else {
        return failure(StatusCode::BAD_REQUEST, "folder is required");
    };
    let daemon = match daemon_of(&hub, &grant.machine) {
        Ok(daemon) => daemon,
        Err(why) => return refused(why),
    };
    let _permit = match permit(&hub, &grant.machine) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    // Encoded again here, so only the folder reaches the daemon.
    let path = format!("/saved?folder={}", encoded(&folder));
    let request = wire(None, "GET", path, b"", "application/json");
    match daemon.link.ask(request, Duration::from_secs(15)).await {
        Ok(reply) => relayed(reply),
        Err(why) => refused(why),
    }
}

/// A place for one more pairing call from `address`, if it has not made too many.
fn pairing_allowed(hub: &Hub, address: IpAddr) -> bool {
    let now = Instant::now();
    let mut pairs = lock(&hub.pairs);
    pairs.retain(|_, (since, _)| now.duration_since(*since) < Duration::from_secs(60));
    if pairs.len() >= CAPACITY && !pairs.contains_key(&address) {
        return false;
    }
    let (_, count) = pairs.entry(address).or_insert((now, 0));
    *count += 1;
    *count <= PAIRS_PER_ADDRESS
}

fn machine_shaped(machine: &str) -> bool {
    machine.len() == 64
        && machine
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `POST /api/pair/{machine}`: a phone's pairing request, before it has any grant, for
/// the machine's daemon to answer while `bhai pair` runs there.
async fn pair(
    State(hub): State<Arc<Hub>>,
    Extension(Client(address)): Extension<Client>,
    RoutePath(machine): RoutePath<String>,
    body: Bytes,
) -> Response {
    if !machine_shaped(&machine) {
        return failure(StatusCode::BAD_REQUEST, "invalid machine id");
    }
    if !pairing_allowed(&hub, address) {
        return failure(StatusCode::TOO_MANY_REQUESTS, "too many pairing attempts");
    }
    let _permit = match permit(&hub, &machine) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    let daemon = match daemon_of(&hub, &machine) {
        Ok(daemon) => daemon,
        Err(why) => return refused(why),
    };
    let request = wire(None, "POST", "/pair".into(), &body, "application/json");
    match daemon.link.ask(request, Duration::from_secs(15)).await {
        Ok(reply) => relayed(reply),
        Err(why) => refused(why),
    }
}

/// `GET /api/pair/{machine}/{pairing}`: whether the machine approved the pairing yet,
/// waiting a little for it.
async fn paired(
    State(hub): State<Arc<Hub>>,
    Extension(Client(address)): Extension<Client>,
    RoutePath((machine, pairing)): RoutePath<(String, String)>,
) -> Response {
    if !machine_shaped(&machine) || uuid::Uuid::parse_str(&pairing).is_err() {
        return failure(StatusCode::BAD_REQUEST, "invalid pairing");
    }
    if !pairing_allowed(&hub, address) {
        return failure(StatusCode::TOO_MANY_REQUESTS, "too many pairing attempts");
    }
    let _permit = match permit(&hub, &machine) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    let daemon = match daemon_of(&hub, &machine) {
        Ok(daemon) => daemon,
        Err(why) => return refused(why),
    };
    let request = wire(
        None,
        "GET",
        format!("/pair/{pairing}"),
        b"",
        "application/json",
    );
    match daemon.link.ask(request, Duration::from_secs(30)).await {
        Ok(reply) => relayed(reply),
        Err(why) => refused(why),
    }
}

/// `POST /api/e2e`: a paired device's frame for its machine, carried as it is. The
/// relay reads nothing in it; the grant says which machine, and the machine decides
/// whether the device may.
async fn e2e(State(hub): State<Arc<Hub>>, request: axum::extract::Request) -> Response {
    let Some(grant) = authorized(&hub, request.headers(), "device") else {
        return failure(StatusCode::UNAUTHORIZED, "authenticate again");
    };
    let _permit = match permit(&hub, &grant.machine) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    // And a share for the device, so one phone cannot hold all of its machine's.
    let device = format!("device {}", grant.device.as_deref().unwrap_or_default());
    let _share = match permit_up_to(&hub, &device, REQUESTS_PER_DEVICE) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    let daemon = match daemon_of(&hub, &grant.machine) {
        Ok(daemon) => daemon,
        Err(why) => return refused(why),
    };
    let bytes = match body(request.into_body(), LIMIT).await {
        Ok(bytes) => bytes,
        Err(why) => return refused(why),
    };
    let request = wire(None, "POST", "/e2e".into(), &bytes, "application/json");
    match daemon.link.ask(request, START_WAIT).await {
        Ok(reply) => relayed(reply),
        Err(why) => refused(why),
    }
}

/// The machine and device a device's grant is for: only a paired device keeps a
/// record here.
fn device_of(hub: &Hub, headers: &HeaderMap) -> Result<(String, String), Refused> {
    if let Some(Grant {
        machine,
        device: Some(device),
        ..
    }) = authorized(hub, headers, "device")
    {
        return Ok((machine, device));
    }
    if authorized(hub, headers, "controller").is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            "only a paired device registers here: pair this phone with `bhai pair`",
        ));
    }
    Err((StatusCode::UNAUTHORIZED, "authenticate again"))
}

/// What the store answered a change made off the async threads, or why the relay
/// could not keep it.
fn kept<T>(
    changed: Result<Result<T, crate::store::Refusal>, tokio::task::JoinError>,
) -> Result<T, Refused> {
    match changed {
        Ok(Ok(record)) => Ok(record),
        Ok(Err(crate::store::Refusal::Full)) => Err((
            StatusCode::TOO_MANY_REQUESTS,
            "too many devices are registered",
        )),
        Ok(Err(crate::store::Refusal::Crowded)) => Err((
            StatusCode::TOO_MANY_REQUESTS,
            "this device keeps too many notes: delete some",
        )),
        Ok(Err(crate::store::Refusal::Disk(error))) => {
            eprintln!("bhai: relay could not keep a device record: {error:#}");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "the relay could not keep that",
            ))
        }
        Err(_) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "the relay could not keep that",
        )),
    }
}

/// Change a device's record off the async threads, since it is written to disk.
async fn update_device(
    hub: &Arc<Hub>,
    machine: String,
    device: String,
    change: impl FnOnce(&mut crate::store::Device) + Send + 'static,
) -> Result<crate::store::Device, Refused> {
    let store = Arc::clone(&hub.push.store);
    kept(tokio::task::spawn_blocking(move || store.update(&machine, &device, change)).await)
}

/// What a device may read back of its push registration: which kinds it has a token
/// for and for which of Apple's services, never the tokens.
fn push_state(hub: &Hub, record: Option<&crate::store::Device>) -> Response {
    let tokens: std::collections::BTreeMap<_, _> = record
        .map(|record| record.tokens.iter().map(|(kind, token)| (*kind, token.env)))
        .into_iter()
        .flatten()
        .collect();
    Json(json!({"apns": hub.push.configured(), "tokens": tokens})).into_response()
}

/// `GET /api/device/push`: whether this relay sends pushes, and what the device has
/// registered.
async fn device_push(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let (machine, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    push_state(&hub, hub.push.store.device(&machine, &device).as_ref())
}

/// `POST /api/device/push`: each kind named gets that token, or with `null` loses the
/// one it had; kinds left out keep theirs.
#[derive(Deserialize)]
struct PushTokens {
    env: crate::store::Environment,
    tokens: std::collections::BTreeMap<crate::store::Kind, Option<String>>,
}

async fn register_push(State(hub): State<Arc<Hub>>, headers: HeaderMap, body: Bytes) -> Response {
    let (machine, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    let Ok(PushTokens { env, tokens }) = serde_json::from_slice(&body) else {
        return failure(
            StatusCode::BAD_REQUEST,
            "expected {\"env\": \"sandbox\" | \"production\", \"tokens\": {\"alert\" | \"voip\" | \"liveactivity\": hex or null}}",
        );
    };
    if tokens
        .values()
        .flatten()
        .any(|token| !crate::store::Token::shaped(token))
    {
        return failure(StatusCode::BAD_REQUEST, "a push token is hex");
    }
    let updated = update_device(&hub, machine, device, move |record| {
        for (kind, token) in tokens {
            match token {
                Some(token) => record
                    .tokens
                    .insert(kind, crate::store::Token { token, env }),
                None => record.tokens.remove(&kind),
            };
        }
    })
    .await;
    match updated {
        Ok(record) => push_state(&hub, Some(&record)),
        Err(why) => refused(why),
    }
}

/// `POST /api/device/push/test`: an alert to the calling device, to see that this
/// relay's pushes reach it.
async fn test_push(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let (machine, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    if !hub.push.configured() {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "this relay sends no pushes",
        );
    }
    let outcome = hub
        .push
        .alert(&machine, &[device], &crate::push::Alert::test())
        .await;
    let (status, message) = match outcome {
        crate::push::Outcome { sent: 1, .. } => return Json(json!({"sent": true})).into_response(),
        crate::push::Outcome { limited: 1, .. } => {
            (StatusCode::TOO_MANY_REQUESTS, "too many alerts: wait")
        }
        crate::push::Outcome {
            unregistered: 1, ..
        } => (StatusCode::CONFLICT, "no alert token is registered"),
        crate::push::Outcome { gone: 1, .. } => (
            StatusCode::GONE,
            "Apple no longer knows that token: register again",
        ),
        _ => (StatusCode::BAD_GATEWAY, "Apple did not take the push"),
    };
    failure(status, message)
}

fn mode_state(record: Option<&crate::store::Device>) -> Response {
    let record = record.cloned().unwrap_or_default();
    Json(json!({"mode": record.mode, "quiet": record.quiet})).into_response()
}

/// `GET /api/device/mode`: the device's mode and quiet hours, `away` and none until it
/// says otherwise.
async fn device_mode(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let (machine, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    mode_state(hub.push.store.device(&machine, &device).as_ref())
}

/// `POST /api/device/mode`: either field may be left out to keep what is there; `quiet`
/// as `null` ends quiet hours.
#[derive(Deserialize)]
struct ModeChange {
    #[serde(default)]
    mode: Option<crate::store::Mode>,
    #[serde(default, deserialize_with = "given")]
    quiet: Option<Option<crate::store::Quiet>>,
}

/// A field that was sent, `null` included, apart from one left out.
fn given<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

async fn set_mode(State(hub): State<Arc<Hub>>, headers: HeaderMap, body: Bytes) -> Response {
    let (machine, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    let Ok(ModeChange { mode, quiet }) = serde_json::from_slice(&body) else {
        return failure(
            StatusCode::BAD_REQUEST,
            "expected {\"mode\": \"desk\" | \"away\" | \"drive\" | \"sleep\", \"quiet\": {\"start\", \"end\", \"offset\"} or null}",
        );
    };
    if quiet.flatten().is_some_and(|quiet| !quiet.valid()) {
        return failure(
            StatusCode::BAD_REQUEST,
            "quiet hours are minutes of the day (0 to 1439) and minutes east of UTC (-720 to 840)",
        );
    }
    let updated = update_device(&hub, machine, device, move |record| {
        if let Some(mode) = mode {
            record.mode = mode;
        }
        if let Some(quiet) = quiet {
            record.quiet = quiet;
        }
    })
    .await;
    match updated {
        Ok(record) => mode_state(Some(&record)),
        Err(why) => refused(why),
    }
}

/// `GET /api/device/machines`: the machines that list the calling device as paired,
/// each with whether its daemon is linked, when it was last there, and how many of its
/// sessions wait and work while it is. A machine is here on its own word, the device
/// list of its last attention frame, never on the certificate, which outlives a
/// revocation; and whichever machine the grant is for, since a device is its key.
async fn device_machines(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let (_, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    let machines: Vec<Value> = hub
        .push
        .store
        .machines_of(&device)
        .into_iter()
        .map(|(machine, seen)| {
            let online = lock(&hub.daemons).contains_key(&machine);
            let counts = online.then(|| hub.push.heard(&machine)).flatten();
            json!({
                "machine": machine,
                "online": online,
                "last_seen": seen,
                "waiting": counts.map(|(waiting, _)| waiting),
                "working": counts.map(|(_, working)| working),
            })
        })
        .collect();
    Json(json!({"machines": machines})).into_response()
}

fn note_state(id: &str, note: &crate::store::Note) -> Value {
    json!({"id": id, "updated": note.updated, "size": note.size()})
}

/// `GET /api/device/notes`: the calling device's notes, as it sealed them. They are
/// kept by device id, so whichever machine the grant is for, a device reads its own.
async fn device_notes(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    let (_, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    let notes: Vec<Value> = hub
        .push
        .store
        .notes(&device)
        .iter()
        .map(|(id, note)| {
            let mut state = note_state(id, note);
            state["ciphertext"] = json!(note.ciphertext);
            state
        })
        .collect();
    Json(json!({"notes": notes})).into_response()
}

/// `POST /api/device/notes`: keep a note under the id the device gives it, in place of
/// the one it had there.
#[derive(Deserialize)]
struct SealedNote {
    id: String,
    ciphertext: String,
}

async fn keep_note(State(hub): State<Arc<Hub>>, headers: HeaderMap, body: Bytes) -> Response {
    let (_, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    let sealed = serde_json::from_slice(&body)
        .ok()
        .and_then(|SealedNote { id, ciphertext }| {
            let size = crate::store::Note::sealed(&ciphertext)?;
            Some((crate::store::Note::id(&id)?, ciphertext, size))
        });
    let Some((id, ciphertext, size)) = sealed else {
        return failure(
            StatusCode::BAD_REQUEST,
            "expected {\"id\": a UUID, \"ciphertext\": base64url without padding}",
        );
    };
    if size > crate::store::NOTE_BYTES {
        return failure(
            StatusCode::PAYLOAD_TOO_LARGE,
            "a note is at most 4096 bytes",
        );
    }
    let store = Arc::clone(&hub.push.store);
    let named = id.clone();
    let saved =
        tokio::task::spawn_blocking(move || store.keep_note(&device, &named, ciphertext)).await;
    match kept(saved) {
        Ok(note) => Json(note_state(&id, &note)).into_response(),
        Err(why) => refused(why),
    }
}

#[derive(Deserialize)]
struct NoteId {
    id: String,
}

/// `DELETE /api/device/notes?id=<id>`: forget one note.
async fn drop_note(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    query: Result<Query<NoteId>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let (_, device) = match device_of(&hub, &headers) {
        Ok(found) => found,
        Err(why) => return refused(why),
    };
    let id = query
        .ok()
        .and_then(|Query(NoteId { id })| crate::store::Note::id(&id));
    let Some(id) = id else {
        return failure(StatusCode::BAD_REQUEST, "expected ?id=<the note's UUID>");
    };
    let store = Arc::clone(&hub.push.store);
    let dropped = tokio::task::spawn_blocking(move || store.drop_note(&device, &id)).await;
    match kept(dropped) {
        Ok(deleted) => Json(json!({"deleted": deleted})).into_response(),
        Err(why) => refused(why),
    }
}

#[derive(Deserialize)]
struct Registration {
    session: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    project: String,
}

/// The title and the project folder, percent-encoded, which a session sends as headers
/// rather than in the query string, where proxies log it. Older sessions send them in the
/// query, still read when these are absent.
const TITLE_HEADER: &str = "x-bhai-title";
const PROJECT_HEADER: &str = "x-bhai-project";

fn encoded(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// A header `encoded` wrote, decoded; None when absent or not valid.
fn decoded(headers: &HeaderMap, name: &str) -> Option<Option<String>> {
    let value = headers.get(name)?;
    Some(value.to_str().ok().map(|value| {
        url::form_urlencoded::parse(format!("v={value}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())
            .unwrap_or_default()
    }))
}

async fn connect(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    Query(mut registration): Query<Registration>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(grant) = authorized(&hub, &headers, "laptop") else {
        return failure(StatusCode::UNAUTHORIZED, "authenticate again");
    };
    for (name, field) in [
        (TITLE_HEADER, &mut registration.title),
        (PROJECT_HEADER, &mut registration.project),
    ] {
        match decoded(&headers, name) {
            None => {}
            Some(Some(value)) => *field = value,
            Some(None) => return failure(StatusCode::BAD_REQUEST, "invalid session registration"),
        }
    }
    if !crate::peers::valid_id(&registration.session)
        || registration.title.len() > 1024
        || registration.project.len() > 4096
    {
        return failure(StatusCode::BAD_REQUEST, "invalid session registration");
    }
    consume(&hub, &headers);
    upgrade
        .max_message_size(WIRE_LIMIT)
        .max_frame_size(WIRE_LIMIT)
        .on_upgrade(move |socket| connected(hub, grant, registration, socket))
        .into_response()
}

/// A laptop grant opens one link; the token is spent once it does.
fn consume(hub: &Hub, headers: &HeaderMap) {
    if let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
    {
        lock(&hub.grants).remove(token);
    }
}

async fn connected(hub: Arc<Hub>, grant: Grant, registration: Registration, mut socket: WebSocket) {
    let (sender, receiver) = mpsc::channel(32);
    let link = Arc::new(Link::new(
        registration.title,
        registration.project,
        sender,
        hub.tap.clone(),
    ));
    let key = (grant.machine.clone(), registration.session);
    {
        let mut sessions = lock(&hub.sessions);
        let mine = sessions.keys().filter(|(m, _)| *m == key.0).count();
        if !sessions.contains_key(&key) && (sessions.len() >= CAPACITY || mine >= LINKS_PER_MACHINE)
        {
            return;
        }
        if let Some(old) = sessions.insert(key.clone(), Arc::clone(&link)) {
            old.closed.notify_one();
        }
    }
    pump(&mut socket, &link, receiver, &grant, None).await;
    let mut sessions = lock(&hub.sessions);
    if sessions
        .get(&key)
        .is_some_and(|current| current.generation == link.generation)
    {
        sessions.remove(&key);
    }
    lock(&link.pending).clear();
}

/// `GET /daemon`: a machine daemon's link. Its first frame says what it is; a newer link
/// from the same machine replaces this one.
async fn attach_daemon(
    State(hub): State<Arc<Hub>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(grant) = authorized(&hub, &headers, "laptop") else {
        return failure(StatusCode::UNAUTHORIZED, "authenticate again");
    };
    consume(&hub, &headers);
    let mut response = upgrade
        .max_message_size(WIRE_LIMIT)
        .max_frame_size(WIRE_LIMIT)
        .on_upgrade(move |socket| daemon_connected(hub, grant, socket))
        .into_response();
    // A daemon sends attention frames only to a relay that says it reads them.
    response.headers_mut().insert(
        crate::attention::HEADER,
        header::HeaderValue::from_static(crate::attention::TAKES),
    );
    response
}

#[derive(Deserialize)]
struct Introduction {
    hello: Hello,
}

async fn daemon_connected(hub: Arc<Hub>, grant: Grant, mut socket: WebSocket) {
    let first = tokio::time::timeout(Duration::from_secs(10), socket.next()).await;
    let Ok(Some(Ok(Message::Text(text)))) = first else {
        return;
    };
    let Some(hello) = serde_json::from_str::<Introduction>(&text)
        .ok()
        .map(|i| i.hello)
        .filter(Hello::valid)
    else {
        return;
    };
    let (sender, receiver) = mpsc::channel(32);
    let link = Arc::new(Link::new(
        String::new(),
        String::new(),
        sender,
        hub.tap.clone(),
    ));
    {
        let mut daemons = lock(&hub.daemons);
        if !daemons.contains_key(&grant.machine) && daemons.len() >= CAPACITY {
            return;
        }
        let daemon = Arc::new(Daemon {
            link: Arc::clone(&link),
            hello,
            address: grant.address,
        });
        let (host, address) = (daemon.hello.hostname.clone(), daemon.address);
        if let Some(old) = daemons.insert(grant.machine.clone(), daemon) {
            // Two daemons on one machine key fight over the link; say so on both sides.
            eprintln!(
                "bhai relay: machine {}: daemon link from {} ({}) replaced by a newer one from {address} ({host})",
                grant.machine.chars().take(12).collect::<String>(),
                old.address,
                old.hello.hostname,
            );
            *lock(&old.link.replaced) = Some(format!("a newer link from {address} ({host})"));
            old.link.closed.notify_one();
        }
    }
    pump(&mut socket, &link, receiver, &grant, Some(&hub)).await;
    let last = {
        let mut daemons = lock(&hub.daemons);
        let last = daemons
            .get(&grant.machine)
            .is_some_and(|current| current.link.generation == link.generation);
        if last {
            daemons.remove(&grant.machine);
        }
        last
    };
    // With no newer link the machine is offline from now: this is when it was last
    // seen, and its counts are no longer known.
    if last {
        hub.push.left(&grant.machine);
        hub.push.store.heard(&grant.machine, None);
    }
    lock(&link.pending).clear();
}

/// Carry requests down `link` and replies back until it dies, its grant expires or a
/// newer link replaces it. A daemon's link, which comes with `hub`, may also say what
/// waits on its machine.
async fn pump(
    socket: &mut WebSocket,
    link: &Link,
    mut receiver: mpsc::Receiver<WireRequest>,
    grant: &Grant,
    hub: Option<&Arc<Hub>>,
) {
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            _ = link.closed.notified() => break,
            _ = heartbeat.tick() => {
                if heard.elapsed() > DEAD || grant.expires <= Instant::now() || socket.send(Message::Ping(Bytes::new())).await.is_err() { break; }
            }
            request = receiver.recv() => {
                let Some(request) = request else { break; };
                let Ok(text) = serde_json::to_string(&request) else { break; };
                if socket.send(Message::Text(text.into())).await.is_err() { break; }
            }
            message = socket.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        heard = Instant::now();
                        match serde_json::from_str::<WireReply>(&text) {
                            Ok(reply) => if let Some(waiting) = lock(&link.pending).remove(&reply.id) { let _ = waiting.send(reply); },
                            Err(_) => {
                                let Some((hub, frame)) = hub.zip(crate::attention::Attention::read(&text)) else { break; };
                                attend(hub, &grant.machine, &frame);
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) => heard = Instant::now(),
                    Some(Ok(Message::Ping(data))) => { heard = Instant::now(); if socket.send(Message::Pong(data)).await.is_err() { break; } }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => break,
                }
            }
        }
    }
    let why = lock(&link.replaced).take();
    let frame = why.map(|reason| axum::extract::ws::CloseFrame {
        code: REPLACED,
        reason: reason.into(),
    });
    let _ = socket.send(Message::Close(frame)).await;
}

/// Tell a machine's devices what its frame calls for, without holding up its link.
fn attend(hub: &Arc<Hub>, machine: &str, frame: &crate::attention::Attention) {
    hub.push.store.heard(machine, Some(&frame.devices));
    let plan = hub.push.plan(machine, frame);
    if plan == crate::push::Plan::default() {
        return;
    }
    let (hub, machine) = (Arc::clone(hub), machine.to_string());
    tokio::spawn(async move { hub.push.carry_out(&machine, plan).await });
}

async fn proxy(
    State(hub): State<Arc<Hub>>,
    RoutePath((session, path)): RoutePath<(String, String)>,
    request: axum::extract::Request,
) -> Response {
    let grant = match controller(&hub, request.headers()) {
        Ok(grant) => grant,
        Err(why) => return refused(why),
    };
    let _permit = match permit(&hub, &grant.machine) {
        Ok(permit) => permit,
        Err(why) => return refused(why),
    };
    if !crate::peers::valid_id(&session) {
        return failure(StatusCode::BAD_REQUEST, "invalid session id");
    }
    let method = request.method().clone();
    let stop = path == "stop";
    if !(stop && method == Method::POST) && !allowed(&path, method.as_str()) {
        return failure(StatusCode::NOT_FOUND, "unknown remote-control route");
    }
    let id = match request_id(request.headers(), false) {
        Ok(id) => id,
        Err(why) => return refused(why),
    };
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let query = request.uri().query().map(str::to_string);
    let limit = if path == "upload" { LIMIT } else { SMALL };
    let bytes = match body(request.into_body(), limit).await {
        Ok(bytes) => bytes,
        Err(why) => return refused(why),
    };
    let route = match &query {
        Some(query) => format!("{path}?{query}"),
        None => path.clone(),
    };
    let own = (!stop)
        .then(|| {
            lock(&hub.sessions)
                .get(&(grant.machine.clone(), session.clone()))
                .cloned()
        })
        .flatten();
    let (link, route, wait) = match own {
        Some(link) => (link, format!("/{route}"), Duration::from_secs(30)),
        None => match daemon_of(&hub, &grant.machine) {
            Ok(daemon) => {
                // Stopping waits out the session's wind-down.
                let wait = Duration::from_secs(if stop { 45 } else { 30 });
                (
                    Arc::clone(&daemon.link),
                    format!("/sessions/{session}/{route}"),
                    wait,
                )
            }
            Err(_) if stop => {
                return failure(StatusCode::SERVICE_UNAVAILABLE, "machine daemon is offline");
            }
            Err(_) => return failure(StatusCode::NOT_FOUND, "session is offline"),
        },
    };
    match link
        .ask(
            wire(Some(id), method.as_str(), route, &bytes, &content_type),
            wait,
        )
        .await
    {
        Ok(reply) => relayed(reply),
        Err(why) => refused(why),
    }
}

pub(crate) fn allowed(path: &str, method: &str) -> bool {
    if path.contains(['?', '#', '%', '\\'])
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return false;
    }
    match method {
        "GET" => matches!(
            path,
            "state"
                | "snapshot"
                | "context"
                | "permissions"
                | "children"
                | "schedules"
                | "monitors"
                | "background"
                | "file"
                | "transcript/index"
                | "transcript/item"
                | "events/poll"
                | "card"
        ),
        "POST" => {
            matches!(
                path,
                "prompt"
                    | "shell"
                    | "shell/background"
                    | "queue/clear"
                    | "approve"
                    | "reject"
                    | "interrupt"
                    | "interrupt/turn"
                    | "retry"
                    | "resume"
                    | "goal"
                    | "mode"
                    | "model"
                    | "fast"
                    | "allow"
                    | "trust"
                    | "untrust"
                    | "steer"
                    | "schedule"
                    | "schedule/cancel"
                    | "background/kill"
                    | "upload"
            ) || path
                .strip_prefix("children/")
                .and_then(|path| path.strip_suffix("/interrupt"))
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        }
        _ => false,
    }
}

pub enum Change {
    Enable(String),
    Disable,
    /// Replace the machine key with a fresh one and reconnect under it.
    Rotate,
}

/// Relay tasks belong to the worker, not to a terminal attachment.
#[derive(Default)]
pub struct Controller {
    address: Option<String>,
    control: Option<Control>,
    /// Whether the machine daemon may carry this session when it is linked to the same
    /// relay; only for a session it can see in the peer registry.
    defer: bool,
}

impl Controller {
    pub fn new(address: Option<String>) -> Self {
        Self {
            address,
            control: None,
            defer: false,
        }
    }

    /// Leave remote control to the machine daemon while it is linked to the same relay.
    pub fn deferring(mut self, defer: bool) -> Self {
        self.defer = defer;
        self
    }

    pub fn address(&self) -> Option<&str> {
        self.address.as_deref()
    }

    pub fn active(&self) -> bool {
        self.control.is_some()
    }

    pub fn disable(&mut self) {
        self.control = None;
    }

    pub async fn enable(&mut self, given: &str, session: Arc<Session>, id: String) -> Result<()> {
        let relay = address(given)?;
        if self.active() && self.address.as_deref() == Some(&relay) {
            return Ok(());
        }
        self.open(relay, Identity::machine()?, session, id).await
    }

    async fn open(
        &mut self,
        relay: String,
        identity: Identity,
        session: Arc<Session>,
        id: String,
    ) -> Result<()> {
        let key = machine_path()?;
        let daemon = self
            .defer
            .then(|| key.parent().and_then(Path::parent).map(Path::to_path_buf))
            .flatten();
        let control = Control::start(relay.clone(), identity, Some(key), session, id)
            .await?
            .deferring(daemon);
        self.control = Some(control);
        self.address = Some(relay);
        Ok(())
    }
}

/// Owns both the loopback API and the reconnecting outbound connection.
pub struct Control {
    local: tokio::task::JoinHandle<Result<()>>,
    remote: tokio::task::JoinHandle<()>,
    /// The home whose machine daemon may carry this session instead, shared with the
    /// connection loop.
    daemon: Arc<Mutex<Option<PathBuf>>>,
}

/// How often a session that left remote control to the daemon checks it still has it.
const DAEMON_CHECK: Duration = Duration::from_secs(10);

impl Drop for Control {
    fn drop(&mut self) {
        self.remote.abort();
        self.local.abort();
    }
}

impl Control {
    /// With `key`, the key is read from there again for each connection, so a rotated
    /// key takes effect on the next one; `identity` is used while it cannot be read.
    pub async fn start(
        relay: String,
        identity: Identity,
        key: Option<PathBuf>,
        session: Arc<Session>,
        id: String,
    ) -> Result<Self> {
        let listener = server::bind(0).await?;
        let local = format!("http://{}", listener.local_addr()?);
        let token = server::mint();
        crate::redact::register(&token);
        let registration = Registration {
            session: id,
            title: session.title().unwrap_or_else(|| "bhai".into()),
            project: session.roots().0.display().to_string(),
        };
        let local_task = tokio::spawn(server::serve(listener, session, token.clone()));
        let daemon: Arc<Mutex<Option<PathBuf>>> = Arc::default();
        let shared = Arc::clone(&daemon);
        let remote = tokio::spawn(async move {
            let daemon = shared;
            let client = reqwest::Client::builder()
                .http1_only()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .build();
            let Ok(client) = client else {
                return;
            };
            let mut seen = Replies::default();
            let mut first = true;
            loop {
                let home = lock(&daemon).clone();
                if let Some(home) = home {
                    // `--rc` starts a daemon beside the session: give it a moment to link
                    // first, unless none is running a second in.
                    let mut waited = Duration::ZERO;
                    while first
                        && waited < Duration::from_secs(5)
                        && !crate::machine::carries(&home, &relay)
                        && (waited < Duration::from_secs(1)
                            || crate::machine::running(&home).is_some())
                    {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        waited += Duration::from_millis(250);
                    }
                    if crate::machine::carries(&home, &relay) {
                        first = false;
                        tokio::time::sleep(DAEMON_CHECK).await;
                        continue;
                    }
                }
                first = false;
                // Its own link carries only the machine key's controllers.
                let home = key.as_deref().and_then(Path::parent).and_then(Path::parent);
                if home.is_some_and(|home| !legacy_controller(home)) {
                    tokio::time::sleep(DAEMON_CHECK).await;
                    continue;
                }
                let reloaded = key.as_deref().and_then(|key| Identity::load(key).ok());
                let _ = carry(
                    &client,
                    &relay,
                    reloaded.as_ref().unwrap_or(&identity),
                    &registration,
                    &local,
                    &token,
                    &mut seen,
                )
                .await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        Ok(Self {
            local: local_task,
            remote,
            daemon,
        })
    }

    /// Leave remote control to the machine daemon of `home` while it is linked to the
    /// same relay; the session's own link is kept as the fallback.
    pub fn deferring(self, home: Option<PathBuf>) -> Self {
        *lock(&self.daemon) = home;
        self
    }
}

#[derive(Default)]
pub(crate) struct Replies {
    rows: VecDeque<(String, [u8; 32], WireReply)>,
}

fn fingerprint(request: &WireRequest) -> [u8; 32] {
    let mut hash = Sha256::new();
    for field in [
        &request.method,
        &request.path,
        &request.content_type,
        &request.body,
    ] {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    hash.finalize().into()
}

impl Replies {
    fn get(&self, request: &WireRequest) -> Option<WireReply> {
        self.rows
            .iter()
            .find(|(id, _, _)| *id == request.id)
            .map(|(_, hash, reply)| {
                if *hash == fingerprint(request) {
                    reply.clone()
                } else {
                    WireReply::error(
                        request.id.clone(),
                        409,
                        "request id was used for a different action",
                    )
                }
            })
    }
    fn insert(&mut self, request: WireRequest, reply: WireReply) {
        if self.rows.len() >= 512 {
            self.rows.pop_front();
        }
        let hash = fingerprint(&request);
        let reply = if reply.body.len() > 64 * 1024 {
            WireReply::error(
                request.id.clone(),
                409,
                "action already completed; refetch session state for its result",
            )
        } else {
            reply
        };
        self.rows.push_back((request.id, hash, reply));
    }
}

/// Sign the relay's challenge as `role` and answer its bearer token. The relay's origin
/// is signed in; a relay from before that refuses it, and is asked again the older way.
pub async fn login(
    client: &reqwest::Client,
    relay: &str,
    identity: &Identity,
    role: &str,
) -> Result<String> {
    match login_as(client, relay, identity, role, Some(relay)).await {
        Err(e)
            if e.downcast_ref::<reqwest::Error>()
                .and_then(reqwest::Error::status)
                == Some(StatusCode::UNAUTHORIZED) =>
        {
            login_as(client, relay, identity, role, None).await
        }
        result => result,
    }
}

/// Log in to the relay as a paired device: sign its `bhai-rc-v2` challenge with the
/// device key and show the machine's certificate. Answers a grant for `/api/e2e`.
pub async fn login_device(
    client: &reqwest::Client,
    relay: &str,
    key: &crate::e2e::SigningKey,
    certificate: &crate::e2e::Certificate,
) -> Result<String> {
    let nonce: Value = client
        .get(format!("{relay}/api/challenge"))
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let nonce = nonce["nonce"]
        .as_str()
        .context("relay returned no challenge")?
        .to_string();
    let signature = key.sign(challenge_v2(relay, "device", &nonce).as_bytes())?;
    let auth = Auth {
        nonce,
        role: "device".into(),
        origin: Some(relay.to_string()),
        public_key: B64.encode(key.public()),
        signature: B64.encode(signature),
        certificate: Some(certificate.clone()),
    };
    let grant: Value = client
        .post(format!("{relay}/api/auth"))
        .json(&auth)
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(grant["token"]
        .as_str()
        .context("relay returned no authorization")?
        .to_string())
}

async fn login_as(
    client: &reqwest::Client,
    relay: &str,
    identity: &Identity,
    role: &str,
    origin: Option<&str>,
) -> Result<String> {
    let nonce: Value = client
        .get(format!("{relay}/api/challenge"))
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let auth = identity.auth(
        nonce["nonce"]
            .as_str()
            .context("relay returned no challenge")?
            .to_string(),
        role,
        origin,
    )?;
    let grant: Value = client
        .post(format!("{relay}/api/auth"))
        .json(&auth)
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(grant["token"]
        .as_str()
        .context("relay returned no authorization")?
        .to_string())
}

async fn carry(
    client: &reqwest::Client,
    relay: &str,
    identity: &Identity,
    registration: &Registration,
    local: &str,
    token: &str,
    seen: &mut Replies,
) -> Result<()> {
    let bearer = login(client, relay, identity, "laptop").await?;
    let (key, accept) = crate::websocket::key();
    let mut url = url::Url::parse(&format!("{relay}/connect"))?;
    // Empty title and project keep a relay from before the headers accepting the link.
    url.query_pairs_mut().extend_pairs([
        ("session", registration.session.as_str()),
        ("title", ""),
        ("project", ""),
    ]);
    let response = client
        .get(url)
        .bearer_auth(bearer)
        .header(TITLE_HEADER, encoded(&registration.title))
        .header(PROJECT_HEADER, encoded(&registration.project))
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", key)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    let mut connection = crate::websocket::open(response, &accept)
        .await
        .map_err(|_| anyhow::anyhow!("relay WebSocket upgrade failed"))?;
    loop {
        let frame = tokio::time::timeout(DEAD, connection.ws.next())
            .await?
            .context("relay disconnected")??;
        match frame {
            ClientMessage::Text(text) => {
                let request: WireRequest = serde_json::from_str(&text)?;
                let reply = match seen.get(&request) {
                    Some(reply) => reply,
                    None => {
                        let reply = dispatch(client, local, token, &request).await;
                        // Reads do not evict action receipts on a busy polling controller.
                        if request.method == "POST" {
                            seen.insert(request, reply.clone());
                        }
                        reply
                    }
                };
                connection
                    .ws
                    .send(ClientMessage::Text(serde_json::to_string(&reply)?.into()))
                    .await?;
            }
            ClientMessage::Ping(data) => connection.ws.send(ClientMessage::Pong(data)).await?,
            ClientMessage::Pong(_) => {}
            ClientMessage::Close(_) => break,
            _ => bail!("unexpected relay frame"),
        }
    }
    Ok(())
}

async fn dispatch(
    client: &reqwest::Client,
    local: &str,
    token: &str,
    request: &WireRequest,
) -> WireReply {
    let route = request
        .path
        .strip_prefix('/')
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    if !allowed(route, &request.method) || uuid::Uuid::parse_str(&request.id).is_err() {
        return WireReply::error(request.id.clone(), 400, "invalid remote-control request");
    }
    local_request(client, local, token, request, None).await
}

/// Make `request` of the local server at `local`, with its token and the request id,
/// and the paired device's id when it came end to end.
async fn local_request(
    client: &reqwest::Client,
    local: &str,
    token: &str,
    request: &WireRequest,
    device: Option<&str>,
) -> WireReply {
    let result = async {
        let body = B64.decode(&request.body)?;
        if body.len() > LIMIT {
            bail!("request too large");
        }
        let method = reqwest::Method::from_bytes(request.method.as_bytes())?;
        let mut sent = client
            .request(method, format!("{local}{}", request.path))
            .header(server::TOKEN_HEADER, token)
            .header(server::REMOTE_HEADER, "relay")
            .header("x-bhai-request-id", &request.id)
            .header(header::CONTENT_TYPE, &request.content_type);
        if let Some(device) = device {
            sent = sent.header(server::DEVICE_HEADER, device);
        }
        let response = sent
            .body(body)
            .timeout(Duration::from_secs(80))
            .send()
            .await?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if bytes.len() + chunk.len() > LIMIT {
                bail!("response too large");
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok::<_, anyhow::Error>(WireReply {
            id: request.id.clone(),
            status,
            body: B64.encode(&bytes),
            content_type,
        })
    }
    .await;
    result.unwrap_or_else(|_| {
        WireReply::error(request.id.clone(), 502, "local session request failed")
    })
}

/// Paths a relay may ask a daemon for: its own routes, nothing that climbs out of them.
fn daemon_path(path: &str) -> bool {
    let route = path.split('?').next().unwrap_or_default();
    !route.contains(['#', '%', '\\'])
        && route
            .strip_prefix('/')
            .is_some_and(|route| !route.split('/').any(|part| matches!(part, "" | "." | "..")))
        && [
            "/info",
            "/sessions",
            "/cards",
            "/events",
            "/audit",
            "/freeze",
            "/folders",
            "/saved",
        ]
        .iter()
        .any(|root| route == *root || route.starts_with(&format!("{root}/")))
}

/// The daemon's answer to one of its own routes, asked by the relay or inside a frame:
/// a repeated POST gets its first answer, and only the daemon's routes are asked.
async fn answer(
    client: &reqwest::Client,
    local: &str,
    token: &str,
    seen: &Mutex<Replies>,
    request: WireRequest,
    device: Option<&str>,
) -> WireReply {
    let known = lock(seen).get(&request);
    if let Some(reply) = known {
        return reply;
    }
    if !daemon_path(&request.path) || uuid::Uuid::parse_str(&request.id).is_err() {
        return WireReply::error(request.id.clone(), 400, "invalid daemon request");
    }
    let reply = local_request(client, local, token, &request, device).await;
    if request.method == "POST" {
        lock(seen).insert(request, reply.clone());
    }
    reply
}

/// The daemon's answer to a pairing call from the relay, which `crate::e2e::Host`
/// handles in process rather than through the loopback routes; None for anything else.
async fn pairing_reply(host: &crate::e2e::Host, request: &WireRequest) -> Option<WireReply> {
    let answer = match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/pair") => {
            let body = B64.decode(&request.body).unwrap_or_default();
            host.pair_request(&body).map(|value| (200, value))
        }
        ("GET", path) => {
            let pairing = path.strip_prefix("/pair/")?;
            if uuid::Uuid::parse_str(pairing).is_err() {
                return Some(WireReply::error(request.id.clone(), 400, "invalid pairing"));
            }
            host.pair_result(pairing, Duration::from_secs(20)).await
        }
        _ => return None,
    };
    let (status, body) = match answer {
        Ok((status, body)) => (status, body),
        Err(refusal) => (refusal.status, refusal.body()),
    };
    Some(WireReply {
        id: request.id.clone(),
        status,
        body: B64.encode(body.to_string()),
        content_type: "application/json".into(),
    })
}

/// Carry one daemon link: log in as the machine, say what this daemon is, then answer
/// each request from the daemon's loopback routes, several at once, and tell a relay
/// that reads it what waits among `cards`. Returns when the link drops.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn carry_daemon(
    client: &reqwest::Client,
    relay: &str,
    identity: &Identity,
    hello: &Hello,
    local: &str,
    token: &str,
    seen: &Arc<Mutex<Replies>>,
    host: &Arc<crate::e2e::Host>,
    cards: &crate::hub::Hub,
    up: &(dyn Fn() + Sync),
) -> Result<()> {
    let bearer = login(client, relay, identity, "laptop").await?;
    let (key, accept) = crate::websocket::key();
    let response = client
        .get(format!("{relay}/daemon"))
        .bearer_auth(bearer)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", key)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    if response.status() == StatusCode::NOT_FOUND {
        bail!("the relay does not take machine daemons yet");
    }
    let attentive = response
        .headers()
        .get(crate::attention::HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|takes| {
            takes
                .split(',')
                .any(|word| word.trim() == crate::attention::TAKES)
        });
    let connection = crate::websocket::open(response, &accept)
        .await
        .map_err(|_| anyhow::anyhow!("relay WebSocket upgrade failed"))?;
    let (mut sink, mut stream) = connection.ws.split();
    sink.send(ClientMessage::Text(
        json!({ "hello": hello }).to_string().into(),
    ))
    .await?;
    eprintln!("bhai: daemon linked to {relay}");
    up();
    let (out, mut outgoing) = mpsc::channel::<ClientMessage>(64);
    let writer = async move {
        while let Some(message) = outgoing.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
    };
    let reader = async {
        loop {
            let frame = tokio::time::timeout(DEAD, stream.next())
                .await?
                .context("relay disconnected")??;
            match frame {
                ClientMessage::Text(text) => {
                    let request: WireRequest = serde_json::from_str(&text)?;
                    let (client, local, token, seen, out, host) = (
                        client.clone(),
                        local.to_string(),
                        token.to_string(),
                        Arc::clone(seen),
                        out.clone(),
                        Arc::clone(host),
                    );
                    tokio::spawn(async move {
                        let reply = match pairing_reply(&host, &request).await {
                            Some(reply) => reply,
                            None if request.method == "POST" && request.path == "/e2e" => {
                                let body = B64.decode(&request.body).unwrap_or_default();
                                let (status, bytes) = host
                                    .e2e(&body, |inner, device| async move {
                                        let inner = WireRequest {
                                            id: inner.id,
                                            method: inner.method,
                                            path: inner.path,
                                            body: inner.body,
                                            content_type: inner.content_type,
                                        };
                                        let reply = answer(
                                            &client,
                                            &local,
                                            &token,
                                            &seen,
                                            inner,
                                            Some(&device),
                                        )
                                        .await;
                                        crate::e2e::Reply {
                                            id: reply.id,
                                            status: reply.status,
                                            body: reply.body,
                                            content_type: reply.content_type,
                                        }
                                    })
                                    .await;
                                WireReply {
                                    id: request.id.clone(),
                                    status,
                                    body: B64.encode(bytes),
                                    content_type: "application/json".into(),
                                }
                            }
                            None if !legacy_controller(host.home()) => {
                                WireReply::error(request.id.clone(), 403, LEGACY_OFF)
                            }
                            None => answer(&client, &local, &token, &seen, request, None).await,
                        };
                        if let Ok(text) = serde_json::to_string(&reply) {
                            let _ = out.send(ClientMessage::Text(text.into())).await;
                        }
                    });
                }
                ClientMessage::Ping(data) => {
                    let _ = out.send(ClientMessage::Pong(data)).await;
                }
                ClientMessage::Pong(_) => {}
                ClientMessage::Close(Some(frame)) if u16::from(frame.code) == REPLACED => {
                    return Err(Replaced(frame.reason.to_string()).into());
                }
                ClientMessage::Close(_) => break,
                _ => bail!("unexpected relay frame"),
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    // A relay from before would drop the link at a frame that is not a reply.
    let attention = async {
        match attentive {
            true => crate::attention::follow(cards, host.home(), &out).await,
            false => std::future::pending().await,
        }
    };
    tokio::select! {
        result = reader => result,
        _ = writer => Ok(()),
        _ = attention => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity {
            key: rcgen::KeyPair::generate().unwrap(),
        }
    }

    #[tokio::test]
    async fn runtime_controller_starts_once_and_stops_without_ending_the_session() {
        let (tx_user, mut user) = tokio::sync::mpsc::channel(1);
        let (tx_control, mut controls) = tokio::sync::mpsc::channel(1);
        let session = Session::new(
            "test".into(),
            "low".into(),
            "general".into(),
            tx_user,
            tx_control,
            Arc::default(),
            Arc::default(),
            None,
        );
        let listener = server::bind(0).await.unwrap();
        let relay = format!("http://{}", listener.local_addr().unwrap());
        let hub = Arc::new(Hub::default());
        let task = tokio::spawn(async move {
            axum::serve(listener, router(hub)).await.unwrap();
        });
        let mut controller = Controller::new(Some(relay.clone()));
        assert!(!controller.active());
        controller
            .open(
                relay.clone(),
                identity(),
                Arc::clone(&session),
                "runtime-session".into(),
            )
            .await
            .unwrap();
        assert!(controller.active());
        let local = controller.control.as_ref().unwrap().local.abort_handle();
        let remote = controller.control.as_ref().unwrap().remote.abort_handle();
        let task_id = controller.control.as_ref().unwrap().remote.id();
        controller
            .enable(&relay, Arc::clone(&session), "runtime-session".into())
            .await
            .unwrap();
        assert_eq!(controller.control.as_ref().unwrap().remote.id(), task_id);
        assert!(
            controller
                .enable(
                    "http://unsafe.example.com",
                    Arc::clone(&session),
                    "runtime-session".into()
                )
                .await
                .is_err()
        );
        assert!(controller.active());
        controller.disable();
        tokio::task::yield_now().await;
        assert!(!controller.active());
        assert_eq!(controller.address(), Some(relay.as_str()));
        assert!(local.is_finished() && remote.is_finished());
        assert!(user.try_recv().is_err());
        assert!(controls.try_recv().is_err());
        task.abort();
    }

    #[tokio::test]
    async fn a_login_signed_for_one_relay_is_refused_by_another() {
        let hub = Arc::new(Hub::default());
        let here = Extension(Client(IpAddr::from([127, 0, 0, 1])));
        let at = |origin: &str| Extension(Reached(Some(origin.to_string())));
        let identity = identity();
        let mut statuses = Vec::new();
        for (signed, reached) in [
            (Some("https://evil.example"), "https://relay.example"),
            (Some("https://relay.example"), "https://relay.example"),
            (None, "https://relay.example"),
        ] {
            let nonce = server::mint();
            lock(&hub.nonces).insert(nonce.clone(), (Instant::now() + NONCE_TTL, here.0.0));
            let auth = identity.auth(nonce, "laptop", signed).unwrap();
            let response =
                authenticate(State(Arc::clone(&hub)), here, at(reached), Json(auth)).await;
            statuses.push(response.status());
        }
        // v2 for another origin is refused; v2 for this one, and the older v1, pass.
        assert_eq!(
            statuses,
            [StatusCode::UNAUTHORIZED, StatusCode::OK, StatusCode::OK]
        );
        // The origin is inside the signature: changing it after signing breaks it.
        let mut auth = identity
            .auth("n".into(), "laptop", Some("https://evil.example"))
            .unwrap();
        assert!(verified(&auth).is_some());
        auth.origin = Some("https://relay.example".into());
        assert!(verified(&auth).is_none());
        auth.origin = None;
        assert!(verified(&auth).is_none());
    }

    #[test]
    fn the_reached_origin_trusts_only_a_loopback_proxy_for_its_scheme() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "Relay.Example".parse().unwrap());
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        let loopback = Some(std::net::SocketAddr::from(([127, 0, 0, 1], 9)));
        let outside = Some(std::net::SocketAddr::from(([203, 0, 113, 7], 9)));
        assert_eq!(
            reached(loopback, &headers).as_deref(),
            Some("https://relay.example")
        );
        assert_eq!(
            reached(outside, &headers).as_deref(),
            Some("http://relay.example")
        );
        headers.insert(header::HOST, "a/b".parse().unwrap());
        assert_eq!(reached(loopback, &headers), None);
    }

    #[test]
    fn signature_binds_role_nonce_and_machine() {
        let first = identity();
        let mut auth = first.auth("nonce".into(), "controller", None).unwrap();
        assert!(verified(&auth).is_some());
        let other = identity().auth("nonce".into(), "controller", None).unwrap();
        assert_ne!(verified(&auth), verified(&other));
        auth.role = "laptop".into();
        assert!(verified(&auth).is_none());
        auth.role = "controller".into();
        auth.nonce = "another".into();
        assert!(verified(&auth).is_none());
    }

    #[test]
    fn pairing_qr_preserves_modules_and_a_four_module_quiet_zone() {
        let identity = identity();
        let relay = "https://relay.example.com";
        let pairing: Value = serde_json::from_str(&identity.pairing(relay)).unwrap();
        assert_eq!(pairing["v"], 1);
        assert_eq!(pairing["relay"], relay);
        assert!(pairing.get("public_key").is_none());
        assert_eq!(
            B64.decode(pairing["key"].as_str().unwrap()).unwrap(),
            identity.key.serialize_der()
        );
        let expected =
            qrcodegen::QrCode::encode_text(&identity.pairing(relay), qrcodegen::QrCodeEcc::Medium)
                .unwrap();
        let rows = identity.qr(relay).unwrap();
        assert!(rows[0].chars().all(|cell| cell == ' '));
        for (row, line) in rows.iter().enumerate() {
            assert_eq!(line.chars().count(), expected.size() as usize + 8);
            for (column, cell) in line.chars().enumerate() {
                let bits = match cell {
                    '█' => (true, true),
                    '▀' => (true, false),
                    '▄' => (false, true),
                    ' ' => (false, false),
                    _ => panic!("invalid QR cell"),
                };
                let x = column as i32 - 4;
                let y = row as i32 * 2 - 4;
                assert_eq!(
                    bits,
                    (expected.get_module(x, y), expected.get_module(x, y + 1))
                );
            }
        }
    }

    #[test]
    fn machine_keys_are_atomic_stable_and_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = std::env::temp_dir().join(format!("relay-key-{}", server::mint()));
        let path = root.join("control-key.pem");
        let public: Vec<String> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    let path = &path;
                    scope.spawn(move || {
                        B64.encode(Identity::load(path).unwrap().key.public_key_raw())
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect()
        });
        assert!(public.iter().all(|key| key == &public[0]));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let linked = root.join("linked.pem");
        std::os::unix::fs::symlink(&path, &linked).unwrap();
        assert!(Identity::load(&linked).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Identity::load(&path).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rotating_replaces_the_key_with_a_fresh_private_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = std::env::temp_dir().join(format!("relay-rotate-{}", server::mint()));
        let path = root.join("control-key.pem");
        let first = B64.encode(Identity::rotate_at(&path).unwrap().key.public_key_raw());
        // A second rotation overwrites the file and yields a different key.
        let second = B64.encode(Identity::rotate_at(&path).unwrap().key.public_key_raw());
        assert_ne!(first, second);
        // The fresh key loads and the new one is what is on disk now.
        let loaded = B64.encode(Identity::load(&path).unwrap().key.public_key_raw());
        assert_eq!(loaded, second);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn addresses_require_tls_except_on_loopback() {
        assert_eq!(
            address("relay.example.com").unwrap(),
            "https://relay.example.com"
        );
        assert!(address("http://127.0.0.1:8080").is_ok());
        for bad in [
            "http://example.com",
            "https://user:password@example.com",
            "https://example.com/path",
            "https://example.com?key=secret",
        ] {
            assert!(address(bad).is_err());
        }
    }

    #[test]
    fn receipts_deduplicate_actions_and_refuse_changed_requests() {
        let request = WireRequest {
            id: server::mint(),
            method: "POST".into(),
            path: "/prompt".into(),
            body: B64.encode("{}"),
            content_type: "application/json".into(),
        };
        let reply = WireReply::error(request.id.clone(), 200, "accepted");
        let mut seen = Replies::default();
        seen.insert(request.clone(), reply.clone());
        assert_eq!(seen.get(&request).unwrap().body, reply.body);
        let mut changed = request;
        changed.path = "/approve".into();
        assert_eq!(seen.get(&changed).unwrap().status, 409);
    }

    #[test]
    fn routes_cannot_escape_the_session_api() {
        assert!(allowed("prompt", "POST"));
        assert!(allowed("children/abc/interrupt", "POST"));
        for path in [
            "../health",
            "prompt?anything",
            "//example.com",
            "children/../../interrupt",
            "%2e%2e/prompt",
            "events",
        ] {
            assert!(!allowed(path, "GET"));
            assert!(!allowed(path, "POST"));
        }
    }

    async fn login(client: &reqwest::Client, base: &str, key: &Identity, role: &str) -> String {
        let nonce: Value = client
            .get(format!("{base}/api/challenge"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let auth = key
            .auth(nonce["nonce"].as_str().unwrap().into(), role, Some(base))
            .unwrap();
        let response: Value = client
            .post(format!("{base}/api/auth"))
            .json(&auth)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        response["token"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn real_transport_scopes_sessions_reconnects_and_deduplicates_actions() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let relay_listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", relay_listener.local_addr().unwrap());
        let hub = Arc::new(Hub::default());
        let relay_task = tokio::spawn(async move {
            axum::serve(relay_listener, router(hub)).await.unwrap();
        });
        let count = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&count);
        let local = Router::new()
            .route(
                "/snapshot",
                get(|| async { Json(json!({"state":{"working":false},"transcript":[]})) }),
            )
            .route(
                "/prompt",
                post(move || {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"ok":true}))
                    }
                }),
            );
        let local_listener = server::bind(0).await.unwrap();
        let local_base = format!("http://{}", local_listener.local_addr().unwrap());
        let local_task = tokio::spawn(async move {
            axum::serve(local_listener, local).await.unwrap();
        });
        let key = identity();
        let controller = Identity {
            key: rcgen::KeyPair::from_pem(&key.key.serialize_pem()).unwrap(),
        };
        let session = uuid::Uuid::new_v4().to_string();
        let registration = Registration {
            session: session.clone(),
            title: "test".into(),
            project: "/test".into(),
        };
        let (disconnect, mut disconnected) = mpsc::channel(1);
        let relay_base = base.clone();
        let laptop = tokio::spawn(async move {
            let client = reqwest::Client::builder().http1_only().build().unwrap();
            let mut seen = Replies::default();
            loop {
                tokio::select! {
                    _ = carry(&client, &relay_base, &key, &registration, &local_base, "local-token", &mut seen) => {},
                    _ = disconnected.recv() => {},
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let client = reqwest::Client::new();
        let token = login(&client, &base, &controller, "controller").await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let list: Value = client
                    .get(format!("{base}/api/sessions"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if list["sessions"].as_array().unwrap().len() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let route = format!("{base}/api/sessions/{session}");
        let snapshot: Value = client
            .get(format!("{route}/snapshot"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snapshot["state"]["working"], false);
        let stranger = login(&client, &base, &identity(), "controller").await;
        let hidden: Value = client
            .get(format!("{base}/api/sessions"))
            .bearer_auth(&stranger)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(hidden["sessions"].as_array().unwrap().is_empty());
        assert_eq!(
            client
                .get(format!("{route}/snapshot"))
                .bearer_auth(&stranger)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        let id = uuid::Uuid::new_v4().to_string();
        let send = || {
            client
                .post(format!("{route}/prompt"))
                .bearer_auth(&token)
                .header("x-bhai-request-id", &id)
                .json(&json!({"text":"hello","id":id}))
        };
        assert_eq!(send().send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(send().send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        disconnect.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(send().send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(
            client
                .post(format!("{route}/prompt"))
                .bearer_auth(&token)
                .header("x-bhai-request-id", &id)
                .json(&json!({"text":"changed"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        laptop.abort();
        relay_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn a_link_registers_its_title_by_header_or_by_the_older_query() {
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let relay_task = tokio::spawn(async move {
            axum::serve(listener, router(Arc::new(Hub::default())))
                .await
                .unwrap()
        });
        let key = identity();
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        let mut sockets = Vec::new();
        for (id, query, headers) in [
            (
                "new-1",
                "title=&project=",
                Some(("caf\u{e9} & co+", "/w/a b")),
            ),
            ("old-1", "title=Old%20one&project=%2Fw%2Fold", None),
        ] {
            let bearer = login(&client, &base, &key, "laptop").await;
            let (ws_key, accept) = crate::websocket::key();
            let mut request = client
                .get(format!("{base}/connect?session={id}&{query}"))
                .bearer_auth(bearer)
                .header("connection", "Upgrade")
                .header("upgrade", "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", ws_key);
            if let Some((title, project)) = headers {
                request = request
                    .header(TITLE_HEADER, encoded(title))
                    .header(PROJECT_HEADER, encoded(project));
            }
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS, "{id}");
            let Ok(socket) = crate::websocket::open(response, &accept).await else {
                panic!("{id}: no WebSocket");
            };
            sockets.push(socket);
        }
        let controller = Identity {
            key: rcgen::KeyPair::from_pem(&key.key.serialize_pem()).unwrap(),
        };
        let token = login(&client, &base, &controller, "controller").await;
        // The links register once their upgrade is done, after the 101 is answered.
        let list = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let list: Value = client
                    .get(format!("{base}/api/sessions"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if list["sessions"].as_array().unwrap().len() == 2 {
                    break list;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let row = |id: &str| {
            list["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"] == id)
                .cloned()
                .unwrap_or_else(|| panic!("{id} not listed: {list}"))
        };
        assert_eq!(row("new-1")["title"], "caf\u{e9} & co+");
        assert_eq!(row("new-1")["project"], "/w/a b");
        assert_eq!(row("old-1")["title"], "Old one");
        assert_eq!(row("old-1")["project"], "/w/old");
        drop(sockets);
        relay_task.abort();
    }

    /// One HTTP/1.1 request written as given, so the path reaches the relay without a
    /// client normalizing it; answers the status and the raw response.
    async fn raw(addr: &str, request: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        let _ =
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await;
        let text = String::from_utf8_lossy(&response).into_owned();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        (status, text)
    }

    #[tokio::test]
    async fn pairing_calls_need_a_machine_id_and_are_capped_per_address() {
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hub = Arc::new(Hub::default());
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                router(hub).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
        });
        let client = reqwest::Client::new();
        let machine = "a".repeat(64);
        let status = |path: String, post: bool| {
            let client = client.clone();
            async move {
                let request = match post {
                    true => client.post(path).json(&json!({})),
                    false => client.get(path),
                };
                request.send().await.unwrap().status()
            }
        };
        for path in ["x", "A".repeat(64).as_str(), &"a".repeat(63)] {
            let path = format!("{base}/api/pair/{path}");
            assert_eq!(status(path, true).await, StatusCode::BAD_REQUEST);
        }
        let pairing = format!("{base}/api/pair/{machine}/not-a-uuid");
        assert_eq!(status(pairing, false).await, StatusCode::BAD_REQUEST);
        // No daemon for that machine: 503, until the address has asked too often.
        let mut seen = Vec::new();
        for _ in 0..PAIRS_PER_ADDRESS + 2 {
            seen.push(status(format!("{base}/api/pair/{machine}"), true).await);
        }
        assert!(
            seen[..PAIRS_PER_ADDRESS - 4]
                .iter()
                .all(|s| *s == StatusCode::SERVICE_UNAVAILABLE),
            "{seen:?}"
        );
        assert_eq!(seen.last(), Some(&StatusCode::TOO_MANY_REQUESTS));
        task.abort();
    }

    /// A WebSocket to `/daemon` logged in as `key`'s laptop.
    async fn daemon_socket(
        client: &reqwest::Client,
        base: &str,
        key: &Identity,
    ) -> tokio_tungstenite::WebSocketStream<reqwest::Upgraded> {
        let bearer = login(client, base, key, "laptop").await;
        let (ws_key, accept) = crate::websocket::key();
        let response = client
            .get(format!("{base}/daemon"))
            .bearer_auth(bearer)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", ws_key)
            .send()
            .await
            .unwrap();
        let Ok(connection) = crate::websocket::open(response, &accept).await else {
            panic!("no daemon WebSocket");
        };
        connection.ws
    }

    #[tokio::test]
    async fn a_device_logs_in_only_as_a_device_and_reaches_only_its_machine_end_to_end() {
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hub = Arc::new(Hub::default());
        let served = Arc::clone(&hub);
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                router(served).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
        });
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        let machine = identity();
        let device = crate::e2e::SigningKey::generate().unwrap();
        let certificate = crate::e2e::Certificate::issue(
            &machine.signing_key().unwrap(),
            &device.public(),
            "phone",
            crate::e2e::now(),
        )
        .unwrap();
        let token = login_device(&client, &base, &device, &certificate)
            .await
            .unwrap();
        let grant = lock(&hub.grants).get(&token).cloned().unwrap();
        assert_eq!(
            (grant.role.as_str(), grant.machine.as_str()),
            ("device", machine.id().as_str())
        );
        assert_eq!(grant.device.as_deref(), Some(certificate.device.as_str()));

        // Never a plain controller, never the machine's links (B6).
        let get = |path: &str| client.get(format!("{base}{path}")).bearer_auth(&token);
        assert_eq!(get("/api/sessions").send().await.unwrap().status(), 403);
        assert_eq!(get("/api/folders").send().await.unwrap().status(), 403);
        assert_eq!(
            get("/api/sessions/abc-1/state")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        for path in ["/daemon", "/connect?session=abc-1"] {
            let (ws_key, _) = crate::websocket::key();
            let status = get(path)
                .header("connection", "Upgrade")
                .header("upgrade", "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", ws_key)
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(status, 401, "{path}");
        }

        // Logins that are refused: a certificate on another role, a device without its
        // certificate or without the origin, another key's certificate, a forged one.
        let here = Extension(Client(IpAddr::from([127, 0, 0, 1])));
        let reached = || Extension(Reached(Some(base.clone())));
        let attempt = |role: &str,
                       origin: Option<&str>,
                       key: &crate::e2e::SigningKey,
                       certificate: Option<crate::e2e::Certificate>| {
            let nonce = server::mint();
            lock(&hub.nonces).insert(nonce.clone(), (Instant::now() + NONCE_TTL, here.0.0));
            let message = match origin {
                Some(origin) => challenge_v2(origin, role, &nonce),
                None => challenge(role, &nonce),
            };
            Auth {
                nonce,
                role: role.into(),
                origin: origin.map(str::to_string),
                public_key: B64.encode(key.public()),
                signature: B64.encode(key.sign(message.as_bytes()).unwrap()),
                certificate,
            }
        };
        let other = crate::e2e::SigningKey::generate().unwrap();
        let mut forged =
            crate::e2e::Certificate::issue(&other, &device.public(), "phone", 1).unwrap();
        forged.machine = certificate.machine.clone();
        forged.machine_key = certificate.machine_key.clone();
        for auth in [
            attempt("laptop", Some(&base), &device, Some(certificate.clone())),
            attempt(
                "controller",
                Some(&base),
                &device,
                Some(certificate.clone()),
            ),
            attempt("device", Some(&base), &device, None),
            attempt("device", None, &device, Some(certificate.clone())),
            attempt("device", Some(&base), &other, Some(certificate.clone())),
            attempt("device", Some(&base), &device, Some(forged)),
        ] {
            let response = authenticate(State(Arc::clone(&hub)), here, reached(), Json(auth)).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let fine = attempt("device", Some(&base), &device, Some(certificate.clone()));
        let response = authenticate(State(Arc::clone(&hub)), here, reached(), Json(fine)).await;
        assert_eq!(response.status(), StatusCode::OK);

        // The frame reaches the machine's daemon as it was sent, and its answer comes
        // back as it was given; a controller cannot use the route.
        let e2e = |token: &str, body: &'static [u8]| {
            client
                .post(format!("{base}/api/e2e"))
                .bearer_auth(token)
                .body(body)
        };
        assert_eq!(e2e(&token, b"{}").send().await.unwrap().status(), 503);
        let mut socket = daemon_socket(&client, &base, &machine).await;
        socket
            .send(ClientMessage::Text(
                json!({"hello": hello("m")}).to_string().into(),
            ))
            .await
            .unwrap();
        let daemon = tokio::spawn(async move {
            let mut reached = Vec::new();
            while let Some(Ok(frame)) = socket.next().await {
                let ClientMessage::Text(text) = frame else {
                    continue;
                };
                let request: WireRequest = serde_json::from_str(&text).unwrap();
                reached.push((
                    request.method.clone(),
                    request.path.clone(),
                    B64.decode(&request.body).unwrap(),
                ));
                let reply = WireReply {
                    id: request.id,
                    status: 200,
                    body: B64.encode(b"{\"type\":\"frame\",\"opaque\":true}"),
                    content_type: "application/json".into(),
                };
                let text = serde_json::to_string(&reply).unwrap();
                if socket.send(ClientMessage::Text(text.into())).await.is_err()
                    || reached.len() == 1
                {
                    return reached;
                }
            }
            reached
        });
        let answered = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let response = e2e(&token, b"{\"type\":\"frame\",\"x\":1}")
                    .send()
                    .await
                    .unwrap();
                if response.status() == 200 {
                    return response.bytes().await.unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(&answered[..], b"{\"type\":\"frame\",\"opaque\":true}");
        let reached = daemon.await.unwrap();
        assert_eq!(
            reached,
            [(
                "POST".to_string(),
                "/e2e".to_string(),
                b"{\"type\":\"frame\",\"x\":1}".to_vec()
            )]
        );
        let controller = login(&client, &base, &machine, "controller").await;
        assert_eq!(e2e(&controller, b"{}").send().await.unwrap().status(), 401);
        task.abort();
    }

    #[tokio::test]
    async fn abuse_is_refused_before_it_reaches_a_machine() {
        let listener = server::bind(0).await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let base = format!("http://{addr}");
        let hub = Arc::new(Hub::default());
        let served = Arc::clone(&hub);
        let relay_task = tokio::spawn(async move {
            axum::serve(
                listener,
                router(served).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap()
        });
        let key = identity();
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        let controller = Identity {
            key: rcgen::KeyPair::from_pem(&key.key.serialize_pem()).unwrap(),
        };
        let token = login(&client, &base, &controller, "controller").await;
        let daemon_listed = || !lock(&hub.daemons).is_empty();
        let until = |linked: bool| async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while daemon_listed() != linked {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .is_ok()
        };

        // A first frame that is not a hello, and a binary frame on a linked daemon, each
        // drop the link.
        let mut garbage = daemon_socket(&client, &base, &key).await;
        garbage
            .send(ClientMessage::Text("not json".into()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!daemon_listed(), "a garbage hello was linked");
        let hello = json!({"hello": hello("abuse")}).to_string();
        let mut binary = daemon_socket(&client, &base, &key).await;
        binary
            .send(ClientMessage::Text(hello.clone().into()))
            .await
            .unwrap();
        assert!(until(true).await, "a hello was not linked");
        binary
            .send(ClientMessage::Binary(vec![0xff; 32].into()))
            .await
            .unwrap();
        assert!(until(false).await, "a binary frame kept the link");

        // A daemon that records what reaches it, and answers as a hostile machine might.
        let mut socket = daemon_socket(&client, &base, &key).await;
        socket
            .send(ClientMessage::Text(hello.into()))
            .await
            .unwrap();
        let reached: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&reached);
        let daemon = tokio::spawn(async move {
            while let Some(Ok(frame)) = socket.next().await {
                let ClientMessage::Text(text) = frame else {
                    continue;
                };
                let request: Value = serde_json::from_str(&text).unwrap();
                lock(&seen).push(request["path"].as_str().unwrap().to_string());
                let reply = json!({
                    "id": request["id"], "status": 101,
                    "body": B64.encode("<script>alert(1)</script>"),
                    "content_type": "text/html",
                });
                let _ = socket
                    .send(ClientMessage::Text(reply.to_string().into()))
                    .await;
            }
        });
        assert!(until(true).await, "a hello was not linked");

        let request = |method: &str, path: &str, extra: &str| {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
        };
        for (path, want) in [
            ("/api/sessions/s1/%2e%2e/state", 404),
            ("/api/sessions/s1/..%2fstate", 404),
            ("/api/sessions/s1/state%2f..", 404),
            ("/api/sessions/s1//state", 404),
            ("/api/sessions/s1/state%3fx=1", 404),
            ("/api/sessions/s1/%252e%252e/state", 404),
            ("/api/sessions/s1/state%00", 404),
            ("/api/sessions/s1/sessions%2fs2%2fstate", 404),
            ("/api/sessions/%2e%2e/state", 400),
            ("/api/sessions/a%2fb/state", 400),
            ("/api/sessions/s1%2f..%2fs2/state", 400),
        ] {
            let (status, text) = raw(&addr, &request("GET", path, "")).await;
            assert_eq!(status, want, "{path}: {text}");
        }
        let (status, text) = raw(
            &addr,
            &request(
                "GET",
                "/api/sessions/s1/state",
                "x-bhai-request-id: ../../x\r\n",
            ),
        )
        .await;
        assert_eq!(status, 400, "{text}");
        assert!(lock(&reached).is_empty(), "reached: {:?}", lock(&reached));

        // What does get through is the route asked for, and its answer is defanged.
        let (status, text) = raw(
            &addr,
            &request("GET", "/api/sessions/s1/state?x=%0d%0a", ""),
        )
        .await;
        assert_eq!(status, 502, "{text}");
        let lower = text.to_ascii_lowercase();
        assert!(
            lower.contains("content-type: application/octet-stream"),
            "{text}"
        );
        assert!(!lower.contains("text/html"), "{text}");
        assert_eq!(*lock(&reached), ["/sessions/s1/state?x=%0d%0a"]);

        // Bodies past the limits are refused before anything is asked.
        let big = format!("{{\"folder\":\"{}\"}}", "a".repeat(SMALL + 1));
        let response = client
            .post(format!("{base}/api/sessions"))
            .bearer_auth(&token)
            .header("x-bhai-request-id", uuid::Uuid::new_v4().to_string())
            .header("content-type", "application/json")
            .body(big)
            .send()
            .await;
        if let Ok(response) = response {
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        }
        let auth = client
            .post(format!("{base}/api/auth"))
            .header("content-type", "application/json")
            .body(format!("{{\"nonce\":\"{}\"}}", "n".repeat(5000)))
            .send()
            .await
            .unwrap();
        assert_eq!(auth.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(lock(&reached).len(), 1);

        daemon.abort();
        relay_task.abort();
    }

    #[tokio::test]
    async fn a_session_link_reads_a_rotated_key_when_it_reconnects() {
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hub = Arc::new(Hub::default());
        let relay_task = tokio::spawn({
            let hub = Arc::clone(&hub);
            async move { axum::serve(listener, router(hub)).await.unwrap() }
        });
        let (tx_user, _user) = mpsc::channel(1);
        let (tx_control, _control) = mpsc::channel(1);
        let session = Session::new(
            "test-model".into(),
            "medium".into(),
            "general".into(),
            tx_user,
            tx_control,
            Arc::new(crate::agent::Cancel::default()),
            Arc::default(),
            None,
        );
        let dir = crate::tools::temp_dir();
        let path = dir.join("control-key.pem");
        let first = Identity::load(&path).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let started = Identity::load(&path).unwrap();
        let _remote = Control::start(
            base.clone(),
            started,
            Some(path.clone()),
            session,
            id.clone(),
        )
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let listed = |key: Identity| {
            let (client, base, id) = (client.clone(), base.clone(), id.clone());
            async move {
                let token = login(&client, &base, &key, "controller").await;
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let list: Value = client
                            .get(format!("{base}/api/sessions"))
                            .bearer_auth(&token)
                            .send()
                            .await
                            .unwrap()
                            .json()
                            .await
                            .unwrap();
                        if list["sessions"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|s| s["id"] == id.as_str())
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .is_ok()
            }
        };
        assert!(listed(first).await, "listed for the first key");
        let second = Identity::rotate_at(&path).unwrap();
        // Drop the link from the relay's side; the session dials again.
        for link in lock(&hub.sessions).values() {
            link.closed.notify_one();
        }
        assert!(listed(second).await, "listed for the rotated key");
        relay_task.abort();
    }

    #[tokio::test]
    async fn controller_drives_real_session_prompts_and_permission_decisions() {
        use crate::agent::{AgentEvent, Cancel};
        use crate::permissions::{Answer, Offers, Policy};
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let relay_task = tokio::spawn(async move {
            axum::serve(listener, router(Arc::new(Hub::default())))
                .await
                .unwrap();
        });
        let (tx_user, mut user) = mpsc::channel(1);
        let (tx_control, _control) = mpsc::channel(1);
        let (agent, rx_agent) = mpsc::unbounded_channel();
        let session = Session::new(
            "test-model".into(),
            "medium".into(),
            "general".into(),
            tx_user,
            tx_control,
            Arc::new(Cancel::default()),
            Arc::new(Policy::default()),
            None,
        );
        let pump = tokio::spawn(crate::session::pump(Arc::clone(&session), rx_agent));
        let laptop_key = identity();
        let controller_key = Identity {
            key: rcgen::KeyPair::from_pem(&laptop_key.key.serialize_pem()).unwrap(),
        };
        let id = uuid::Uuid::new_v4().to_string();
        let remote = Control::start(
            base.clone(),
            laptop_key,
            None,
            Arc::clone(&session),
            id.clone(),
        )
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let token = login(&client, &base, &controller_key, "controller").await;
        let route = format!("{base}/api/sessions/{id}");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let response = client
                    .get(format!("{route}/state"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                if response.status() == StatusCode::OK {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // A session's own link carries requests as remote too.
        let bypass = client
            .post(format!("{route}/mode"))
            .bearer_auth(&token)
            .header("x-bhai-request-id", uuid::Uuid::new_v4().to_string())
            .json(&json!({"mode": "bypass"}))
            .send()
            .await
            .unwrap();
        assert_eq!(bypass.status(), StatusCode::FORBIDDEN);
        for (text, expected) in [
            ("/plan", StatusCode::OK),
            ("/prompt-history", StatusCode::BAD_REQUEST),
        ] {
            let request_id = uuid::Uuid::new_v4().to_string();
            let response = client
                .post(format!("{route}/prompt"))
                .bearer_auth(&token)
                .header("x-bhai-request-id", &request_id)
                .json(&json!({"text": text, "id": request_id}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            let body: Value = response.json().await.unwrap();
            assert!(
                body[if expected == StatusCode::OK {
                    "message"
                } else {
                    "error"
                }]
                .is_string()
            );
        }
        assert!(user.try_recv().is_err());
        let prompt_id = uuid::Uuid::new_v4().to_string();
        let response = client
            .post(format!("{route}/prompt"))
            .bearer_auth(&token)
            .header("x-bhai-request-id", &prompt_id)
            .json(&json!({"text":"do work","id":prompt_id}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), user.recv())
                .await
                .unwrap()
                .is_some()
        );
        for approve in [false, true] {
            let (reply, decision) = oneshot::channel();
            agent
                .send(AgentEvent::Approval {
                    child: false,
                    tool: "bash".into(),
                    command: "echo test".into(),
                    preview: None,
                    offers: Offers::default(),
                    reply,
                })
                .unwrap();
            let approval = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(pending) = session.state().pending {
                        return pending.id;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let action_id = uuid::Uuid::new_v4().to_string();
            let action = if approve { "approve" } else { "reject" };
            let response = client
                .post(format!("{route}/{action}"))
                .bearer_auth(&token)
                .header("x-bhai-request-id", &action_id)
                .json(&json!({"id":approval}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let answered = tokio::time::timeout(Duration::from_secs(2), decision)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(matches!(answered, Answer::Reject), !approve);
            let duplicate = client
                .post(format!("{route}/{action}"))
                .bearer_auth(&token)
                .header("x-bhai-request-id", &action_id)
                .json(&json!({"id":approval}))
                .send()
                .await
                .unwrap();
            assert_eq!(duplicate.status(), StatusCode::OK);
        }
        drop(remote);
        relay_task.abort();
        pump.abort();
    }

    #[tokio::test]
    async fn challenge_is_single_use_and_grants_are_role_scoped() {
        let hub = Arc::new(Hub::default());
        let nonce = "test-nonce".to_string();
        let here = Extension(Client(IpAddr::from([127, 0, 0, 1])));
        let origin = || Extension(Reached(Some("https://relay.example".into())));
        lock(&hub.nonces).insert(nonce.clone(), (Instant::now() + NONCE_TTL, here.0.0));
        let identity = identity();
        let auth = identity.auth(nonce.clone(), "controller", None).unwrap();
        let response = authenticate(State(Arc::clone(&hub)), here, origin(), Json(auth)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let again = authenticate(
            State(Arc::clone(&hub)),
            here,
            origin(),
            Json(identity.auth(nonce, "controller", None).unwrap()),
        )
        .await;
        assert_eq!(again.status(), StatusCode::UNAUTHORIZED);
        let (token, _) = lock(&hub.grants)
            .iter()
            .next()
            .map(|(token, grant)| (token.clone(), grant.clone()))
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert!(authorized(&hub, &headers, "controller").is_some());
        assert!(authorized(&hub, &headers, "laptop").is_none());
    }

    /// A stand-in for `bhai daemon`'s loopback routes, counting starts.
    async fn stub_daemon(starts: Arc<std::sync::atomic::AtomicUsize>) -> String {
        use axum::extract::Path as P;
        let local = Router::new()
            .route(
                "/sessions",
                get(|| async {
                    Json(json!({"sessions":[{"id":"abc-1","title":"from daemon","project":"/p","working":true,"attached":false}]}))
                }),
            )
            .route(
                "/sessions/new",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let starts = Arc::clone(&starts);
                    async move {
                        if body["folder"] == "/nope" {
                            return (StatusCode::FORBIDDEN, Json(json!({"error":"outside"})));
                        }
                        assert!(headers.contains_key("x-bhai-request-id"));
                        assert_eq!(headers[server::TOKEN_HEADER], "daemon-token");
                        starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (StatusCode::OK, Json(json!({"id":"new-1"})))
                    }
                }),
            )
            .route(
                "/sessions/{id}/stop",
                post(|P(id): P<String>| async move { Json(json!({"stopped": id == "abc-1"})) }),
            )
            .route(
                "/sessions/{id}/state",
                get(|P(id): P<String>| async move { Json(json!({"working":true,"id":id})) }),
            )
            .route(
                "/folders",
                get(|| async { Json(json!({"roots":["/w"],"recent":[]})) }),
            );
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, local).await.unwrap() });
        base
    }

    fn hello(name: &str) -> Hello {
        Hello {
            hostname: "host".into(),
            name: name.into(),
            version: "0.0.1".into(),
        }
    }

    #[tokio::test]
    async fn a_machine_daemon_lists_starts_and_stops_for_its_own_controller() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let relay_task = tokio::spawn(async move {
            axum::serve(listener, router(Arc::new(Hub::default())))
                .await
                .unwrap();
        });
        let starts = Arc::new(AtomicUsize::new(0));
        let local = stub_daemon(Arc::clone(&starts)).await;
        let key = identity();
        let controller = Identity {
            key: rcgen::KeyPair::from_pem(&key.key.serialize_pem()).unwrap(),
        };
        let client = reqwest::Client::new();
        let token = login(&client, &base, &controller, "controller").await;
        let get = |path: &str| client.get(format!("{base}{path}")).bearer_auth(&token);
        let post = |path: &str, body: Value| {
            client
                .post(format!("{base}{path}"))
                .bearer_auth(&token)
                .json(&body)
        };

        let list: Value = get("/api/sessions")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list, json!({"sessions": [], "daemon": null}));
        let id = uuid::Uuid::new_v4().to_string();
        let offline = post("/api/sessions", json!({"folder":"/w"}))
            .header("x-bhai-request-id", &id)
            .send()
            .await
            .unwrap();
        assert_eq!(offline.status(), StatusCode::SERVICE_UNAVAILABLE);
        let why: Value = offline.json().await.unwrap();
        assert_eq!(why["error"], "machine daemon is offline");
        assert_eq!(get("/api/folders").send().await.unwrap().status(), 503);
        let stop = post("/api/sessions/abc-1/stop", json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(stop.status(), 503);

        let relay = base.clone();
        let (told, mut replaced) = mpsc::unbounded_channel();
        let laptop = tokio::spawn(async move {
            let client = reqwest::Client::builder().http1_only().build().unwrap();
            let seen = Arc::default();
            loop {
                let result = carry_daemon(
                    &client,
                    &relay,
                    &key,
                    &hello("first"),
                    &local,
                    "daemon-token",
                    &seen,
                    &Arc::new(crate::e2e::Host::new(PathBuf::from("/nonexistent"))),
                    &crate::hub::Hub::default(),
                    &|| {},
                )
                .await;
                if let Err(error) = result
                    && let Some(replaced) = error.downcast_ref::<Replaced>()
                {
                    let _ = told.send(replaced.0.clone());
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let list = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let list: Value = get("/api/sessions")
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if !list["daemon"].is_null() {
                    return list;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            list,
            json!({
                "sessions": [{"id":"abc-1","title":"from daemon","project":"/p","connected":true,"working":true,"attached":false,"via":"daemon"}],
                "daemon": {"online":true,"hostname":"host","name":"first","version":"0.0.1"},
            })
        );

        let missing = post("/api/sessions", json!({"folder":"/w"}))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST, "no request id");
        let start =
            || post("/api/sessions", json!({"folder":"/w"})).header("x-bhai-request-id", &id);
        for _ in 0..2 {
            let started = start().send().await.unwrap();
            assert_eq!(started.status(), StatusCode::OK);
            assert_eq!(
                started.json::<Value>().await.unwrap(),
                json!({"id":"new-1"})
            );
        }
        assert_eq!(
            starts.load(Ordering::SeqCst),
            1,
            "a retried start runs once"
        );
        let refused = post("/api/sessions", json!({"folder":"/nope"}))
            .header("x-bhai-request-id", uuid::Uuid::new_v4().to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let folders: Value = get("/api/folders")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(folders["roots"], json!(["/w"]));
        let state: Value = get("/api/sessions/abc-1/state")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(state, json!({"working":true,"id":"abc-1"}));
        assert_eq!(
            get("/api/sessions/abc-1/events")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get("/api/sessions/bad%2Fid/state")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let stopped: Value = post("/api/sessions/abc-1/stop", json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stopped, json!({"stopped":true}));

        for (method, path) in [
            (Method::POST, "/api/sessions"),
            (Method::POST, "/api/sessions/abc-1/stop"),
            (Method::GET, "/api/folders"),
        ] {
            let status = client
                .request(method, format!("{base}{path}"))
                .header("x-bhai-request-id", uuid::Uuid::new_v4().to_string())
                .json(&json!({"folder":"/w"}))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        let stranger = login(&client, &base, &identity(), "controller").await;
        let theirs: Value = client
            .get(format!("{base}/api/sessions"))
            .bearer_auth(&stranger)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(theirs, json!({"sessions": [], "daemon": null}));
        let theirs = client
            .post(format!("{base}/api/sessions"))
            .bearer_auth(&stranger)
            .header("x-bhai-request-id", uuid::Uuid::new_v4().to_string())
            .json(&json!({"folder":"/w"}))
            .send()
            .await
            .unwrap();
        assert_eq!(theirs.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        // A second daemon for the machine replaces the first.
        let again = Identity {
            key: rcgen::KeyPair::from_pem(&controller.key.serialize_pem()).unwrap(),
        };
        let relay = base.clone();
        let second = tokio::spawn(async move {
            let client = reqwest::Client::builder().http1_only().build().unwrap();
            let local = stub_daemon(Arc::default()).await;
            let _ = carry_daemon(
                &client,
                &relay,
                &again,
                &hello("second"),
                &local,
                "daemon-token",
                &Arc::default(),
                &Arc::new(crate::e2e::Host::new(PathBuf::from("/nonexistent"))),
                &crate::hub::Hub::default(),
                &|| {},
            )
            .await;
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let list: Value = get("/api/sessions")
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if list["daemon"]["name"] == "second" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        // The first is told why it was closed.
        let why = tokio::time::timeout(Duration::from_secs(5), replaced.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(why.contains("a newer link from 127.0.0.1"), "{why}");
        laptop.abort();
        second.abort();
        relay_task.abort();
    }

    #[test]
    fn a_daemon_answers_only_its_own_routes() {
        for good in [
            "/sessions",
            "/sessions/new",
            "/sessions/a-1/state?x=1",
            "/folders",
            "/info",
            "/cards",
            "/events?since=0&run=r&wait=25",
        ] {
            assert!(daemon_path(good), "{good}");
        }
        for bad in [
            "/",
            "/sessions/../x",
            "/sessions//x",
            "/foldersx",
            "/other",
            "sessions",
            "/sessions/%2e%2e",
        ] {
            assert!(!daemon_path(bad), "{bad}");
        }
    }

    #[test]
    fn only_a_loopback_proxy_says_where_a_request_came_from() {
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "6.6.6.6, 1.2.3.4".parse().unwrap());
        headers.append("x-forwarded-for", "9.9.9.9 , 5.6.7.8".parse().unwrap());
        let local = "127.0.0.1:5000".parse().ok();
        let remote = "8.8.8.8:5000".parse().ok();
        assert_eq!(client(local, &headers), IpAddr::from([5, 6, 7, 8]));
        assert_eq!(client(remote, &headers), IpAddr::from([8, 8, 8, 8]));
        assert_eq!(
            client(local, &HeaderMap::new()),
            IpAddr::from([127, 0, 0, 1])
        );
        let mut garbage = HeaderMap::new();
        garbage.insert("x-forwarded-for", "not-an-address".parse().unwrap());
        assert_eq!(client(local, &garbage), IpAddr::from([127, 0, 0, 1]));
    }

    #[test]
    fn one_machine_cannot_take_every_place_in_flight() {
        let hub = Arc::new(Hub::default());
        let mine: Vec<_> = (0..REQUESTS_PER_MACHINE)
            .map(|_| permit(&hub, "a").unwrap())
            .collect();
        assert!(permit(&hub, "a").is_err());
        let other = permit(&hub, "b").unwrap();
        drop(mine);
        assert!(permit(&hub, "a").is_ok());
        drop(other);
        let requests = lock(&hub.requests);
        assert_eq!(requests.total, 0);
        assert!(requests.machines.is_empty());
    }

    #[tokio::test]
    async fn challenges_and_grants_are_capped_per_address_and_machine() {
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hub = Arc::new(Hub::default());
        let state = Arc::clone(&hub);
        let task = tokio::spawn(async move {
            let app = router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        let ask = |from: &str| {
            client
                .get(format!("{base}/api/challenge"))
                .header("x-forwarded-for", from)
                .send()
        };
        for _ in 0..NONCES_PER_ADDRESS {
            assert_eq!(ask("1.2.3.4").await.unwrap().status(), StatusCode::OK);
        }
        assert_eq!(
            ask("1.2.3.4").await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(ask("5.6.7.8").await.unwrap().status(), StatusCode::OK);

        let key = identity();
        let first = login(&client, &base, &key, "controller").await;
        let mut last = String::new();
        for _ in 0..GRANTS_PER_MACHINE {
            last = login(&client, &base, &key, "controller").await;
        }
        let status = |token: String| {
            let client = client.clone();
            let base = base.clone();
            async move {
                client
                    .get(format!("{base}/api/sessions"))
                    .bearer_auth(token)
                    .send()
                    .await
                    .unwrap()
                    .status()
            }
        };
        assert_eq!(
            status(first).await,
            StatusCode::UNAUTHORIZED,
            "the oldest went"
        );
        assert_eq!(status(last).await, StatusCode::OK);
        let machine = lock(&hub.grants).values().next().unwrap().machine.clone();
        let held = lock(&hub.grants)
            .values()
            .filter(|g| g.machine == machine)
            .count();
        assert_eq!(held, GRANTS_PER_MACHINE);
        task.abort();
    }

    #[tokio::test]
    async fn bodies_are_read_only_for_a_grant_and_only_so_far() {
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, router(Arc::new(Hub::default())))
                .await
                .unwrap();
        });
        let client = reqwest::Client::new();
        let big = vec![b'x'; SMALL + 1];
        let route = format!("{base}/api/sessions/abc-1/prompt");
        // Refused unread, so the connection may close under the body still being sent.
        match client.post(&route).body(big.clone()).send().await {
            Ok(anonymous) => assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED),
            Err(error) => assert!(error.is_request(), "{error}"),
        }
        let token = login(&client, &base, &identity(), "controller").await;
        let fits = client
            .post(&route)
            .bearer_auth(&token)
            .body(vec![b'x'; SMALL])
            .send()
            .await
            .unwrap();
        assert_eq!(
            fits.status(),
            StatusCode::NOT_FOUND,
            "read, then no session"
        );
        match client
            .post(&route)
            .bearer_auth(&token)
            .body(big.clone())
            .send()
            .await
        {
            Ok(large) => assert_eq!(large.status(), StatusCode::PAYLOAD_TOO_LARGE),
            Err(error) => assert!(error.is_request(), "{error}"),
        }
        match client
            .post(format!("{base}/api/sessions"))
            .bearer_auth(&token)
            .header("x-bhai-request-id", uuid::Uuid::new_v4().to_string())
            .body(big)
            .send()
            .await
        {
            Ok(start) => assert_eq!(
                start.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "no daemon, so unread"
            ),
            Err(error) => assert!(error.is_request(), "{error}"),
        }
        let auth = client
            .post(format!("{base}/api/auth"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(vec![b' '; 8192])
            .send()
            .await
            .unwrap();
        assert_eq!(auth.status(), StatusCode::PAYLOAD_TOO_LARGE);
        task.abort();
    }

    /// A relay over `hub`, and where it is.
    async fn relay_over(hub: Hub) -> (String, Arc<Hub>) {
        let listener = server::bind(0).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hub = Arc::new(hub);
        let served = Arc::clone(&hub);
        tokio::spawn(async move {
            axum::serve(
                listener,
                router(served).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
        });
        (base, hub)
    }

    /// A phone paired with `machine`: its device id, and a device grant at `base`.
    async fn paired(client: &reqwest::Client, base: &str, machine: &Identity) -> (String, String) {
        let device = crate::e2e::SigningKey::generate().unwrap();
        let certificate = crate::e2e::Certificate::issue(
            &machine.signing_key().unwrap(),
            &device.public(),
            "phone",
            crate::e2e::now(),
        )
        .unwrap();
        let token = login_device(client, base, &device, &certificate)
            .await
            .unwrap();
        (certificate.device, token)
    }

    #[tokio::test]
    async fn a_device_registers_push_tokens_and_a_mode_that_survive_a_restart() {
        let dir = crate::tools::temp_dir().join("data");
        let hub = |dir: &Path| Hub {
            push: crate::push::Sender::new(Arc::new(crate::store::Store::open(dir).unwrap()), None),
            ..Hub::default()
        };
        let (base, _) = relay_over(hub(&dir)).await;
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        let machine = identity();
        let (device, token) = paired(&client, &base, &machine).await;
        let get = async |base: &str, token: &str, path: &str| -> (u16, Value) {
            let response = client
                .get(format!("{base}{path}"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            (status, response.json().await.unwrap_or(Value::Null))
        };
        let post = async |token: &str, path: &str, body: Value| -> (u16, Value) {
            let response = client
                .post(format!("{base}{path}"))
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            (status, response.json().await.unwrap_or(Value::Null))
        };
        let hex = |pair: &str, pairs: usize| pair.repeat(pairs);

        // Nothing yet, and this relay has no key to send with.
        assert_eq!(
            get(&base, &token, "/api/device/push").await,
            (200, json!({"apns": false, "tokens": {}}))
        );
        assert_eq!(
            get(&base, &token, "/api/device/mode").await,
            (200, json!({"mode": "away", "quiet": null}))
        );

        // Tokens are taken by kind and never read back.
        let (status, answer) = post(
            &token,
            "/api/device/push",
            json!({"env": "sandbox", "tokens": {"alert": hex("a1", 32), "voip": hex("b2", 32)}}),
        )
        .await;
        assert_eq!(
            (status, &answer),
            (
                200,
                &json!({"apns": false, "tokens": {"alert": "sandbox", "voip": "sandbox"}})
            )
        );
        assert!(!answer.to_string().contains("a1a1"));
        // A kind named again is replaced, `null` drops one, and one left out stays.
        let (status, answer) = post(
            &token,
            "/api/device/push",
            json!({
                "env": "production",
                "tokens": {"alert": hex("c3", 32), "voip": null, "liveactivity": hex("d4", 80)},
            }),
        )
        .await;
        assert_eq!(
            (status, answer),
            (
                200,
                json!({
                    "apns": false,
                    "tokens": {"alert": "production", "liveactivity": "production"},
                })
            )
        );
        let (_, answer) = post(
            &token,
            "/api/device/push",
            json!({"env": "sandbox", "tokens": {}}),
        )
        .await;
        assert_eq!(answer["tokens"]["alert"], "production");

        // A mode, quiet hours, and each changed without the other.
        let night = json!({"start": 1320, "end": 420, "offset": 330});
        assert_eq!(
            post(
                &token,
                "/api/device/mode",
                json!({"mode": "drive", "quiet": night})
            )
            .await,
            (200, json!({"mode": "drive", "quiet": night}))
        );
        assert_eq!(
            post(&token, "/api/device/mode", json!({"mode": "sleep"})).await,
            (200, json!({"mode": "sleep", "quiet": night}))
        );
        assert_eq!(
            post(&token, "/api/device/mode", json!({"quiet": null})).await,
            (200, json!({"mode": "sleep", "quiet": null}))
        );
        assert_eq!(
            post(&token, "/api/device/mode", json!({"quiet": night})).await,
            (200, json!({"mode": "sleep", "quiet": night}))
        );

        // What is refused changes nothing.
        for (path, body) in [
            (
                "/api/device/push",
                json!({"env": "sandbox", "tokens": {"alert": "not hex"}}),
            ),
            (
                "/api/device/push",
                json!({"env": "sandbox", "tokens": {"alert": "../../3/device/abcd"}}),
            ),
            (
                "/api/device/push",
                json!({"env": "sandbox", "tokens": {"sms": hex("a1", 32)}}),
            ),
            (
                "/api/device/push",
                json!({"env": "staging", "tokens": {"alert": hex("a1", 32)}}),
            ),
            (
                "/api/device/push",
                json!({"tokens": {"alert": hex("a1", 32)}}),
            ),
            ("/api/device/mode", json!({"mode": "party"})),
            (
                "/api/device/mode",
                json!({"quiet": {"start": 1440, "end": 0, "offset": 0}}),
            ),
            (
                "/api/device/mode",
                json!({"quiet": {"start": 0, "end": 60, "offset": 900}}),
            ),
            ("/api/device/mode", json!({"quiet": {"start": 0}})),
            ("/api/device/mode", json!("sleep")),
        ] {
            let (status, answer) = post(&token, path, body.clone()).await;
            assert_eq!(status, 400, "{path} {body}");
            assert!(answer["error"].is_string(), "{path} {body}");
        }
        let large = client
            .post(format!("{base}/api/device/push"))
            .bearer_auth(&token)
            .body(vec![b' '; 8192])
            .send()
            .await
            .unwrap();
        assert_eq!(large.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Only a paired device has a record: not the machine key as a controller or a
        // laptop, and no one without a grant, whose body is not even read.
        let controller = login(&client, &base, &machine, "controller").await;
        let laptop = login(&client, &base, &machine, "laptop").await;
        for path in ["/api/device/push", "/api/device/mode"] {
            assert_eq!(get(&base, &controller, path).await.0, 403, "{path}");
            assert_eq!(post(&controller, path, json!("x")).await.0, 403, "{path}");
            assert_eq!(get(&base, &laptop, path).await.0, 401, "{path}");
            assert_eq!(get(&base, "nobody", path).await.0, 401, "{path}");
            assert_eq!(post("nobody", path, json!("x")).await.0, 401, "{path}");
        }
        assert_eq!(
            post(&controller, "/api/device/push/test", json!({}))
                .await
                .0,
            403
        );

        // Another phone of the machine, and a phone of another machine, see their own.
        let (second, other) = paired(&client, &base, &machine).await;
        let (_, stranger) = paired(&client, &base, &identity()).await;
        for token in [&other, &stranger] {
            assert_eq!(
                get(&base, token, "/api/device/push").await.1["tokens"],
                json!({})
            );
            assert_eq!(
                get(&base, token, "/api/device/mode").await.1["mode"],
                "away"
            );
        }
        assert_eq!(
            post(&other, "/api/device/mode", json!({"mode": "desk"}))
                .await
                .0,
            200
        );

        // The files hold it, each its owner's alone, and a new relay reads them.
        use std::os::unix::fs::PermissionsExt as _;
        let folder = dir.join("devices").join(machine.id());
        let mut names: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let mut expected = vec![format!("{device}.json"), format!("{second}.json")];
        expected.sort();
        assert_eq!(names, expected);
        let file = folder.join(format!("{device}.json"));
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let kept: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(kept["tokens"]["alert"]["token"], hex("c3", 32));

        // A grant does not outlive the relay, so the phone logs in again; what it
        // registered is still there.
        let (restarted, kept) = relay_over(hub(&dir)).await;
        assert_eq!(get(&restarted, &token, "/api/device/push").await.0, 401);
        let again = (
            kept.push.store.device(&machine.id(), &device).unwrap(),
            kept.push.store.device(&machine.id(), &second).unwrap(),
        );
        assert_eq!(again.0.mode, crate::store::Mode::Sleep);
        assert_eq!(
            again.0.quiet,
            Some(crate::store::Quiet {
                start: 1320,
                end: 420,
                offset: 330
            })
        );
        assert_eq!(
            again.0.tokens.keys().copied().collect::<Vec<_>>(),
            [crate::store::Kind::Alert, crate::store::Kind::Liveactivity]
        );
        assert_eq!(again.1.mode, crate::store::Mode::Desk);
    }

    #[tokio::test]
    async fn a_device_asks_for_a_test_push_and_gets_only_that() {
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        let machine = identity();
        let post = async |base: &str, token: &str, path: &str, body: Value| -> (u16, Value) {
            let response = client
                .post(format!("{base}{path}"))
                .bearer_auth(token)
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            (status, response.json().await.unwrap_or(Value::Null))
        };

        // A relay with no key says so.
        let (silent, _) = relay_over(Hub::default()).await;
        let (_, token) = paired(&client, &silent, &machine).await;
        assert_eq!(
            post(&silent, &token, "/api/device/push/test", json!({}))
                .await
                .0,
            503
        );

        let apns = crate::apns::mock::Apns::start().await;
        let (base, hub) = relay_over(Hub {
            push: crate::push::Sender::new(Arc::default(), Some(apns.client())),
            ..Hub::default()
        })
        .await;
        let (device, token) = paired(&client, &base, &machine).await;
        let (_, other) = paired(&client, &base, &machine).await;
        // Nothing registered, nothing to send to.
        assert_eq!(
            post(&base, &token, "/api/device/push/test", json!({}))
                .await
                .0,
            409
        );
        let phone = "e5".repeat(32);
        let registered = post(
            &base,
            &token,
            "/api/device/push",
            json!({"env": "production", "tokens": {"alert": phone, "voip": "f6".repeat(32)}}),
        )
        .await;
        assert_eq!(
            registered,
            (
                200,
                json!({"apns": true, "tokens": {"alert": "production", "voip": "production"}})
            )
        );
        assert_eq!(
            post(&base, &token, "/api/device/push/test", json!({})).await,
            (200, json!({"sent": true}))
        );
        // The other phone of the machine has no token and gets nothing.
        assert_eq!(
            post(&base, &other, "/api/device/push/test", json!({}))
                .await
                .0,
            409
        );
        let seen = apns.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].token, phone);
        assert_eq!(seen[0].header("apns-push-type"), "alert");
        assert_eq!(seen[0].body["machine"], machine.id());
        assert_eq!(seen[0].body["aps"]["alert"]["title"], "bhai");

        // Apple forgetting the token unregisters it here, and only it.
        apns.answer(&phone, 410, "Unregistered", 1);
        assert_eq!(
            post(&base, &token, "/api/device/push/test", json!({}))
                .await
                .0,
            410
        );
        let record = hub.push.store.device(&machine.id(), &device).unwrap();
        assert_eq!(
            record.tokens.keys().copied().collect::<Vec<_>>(),
            [crate::store::Kind::Voip]
        );
        assert_eq!(
            post(&base, &token, "/api/device/push/test", json!({}))
                .await
                .0,
            409
        );

        // Apple refusing is a 502, and the phone cannot make the relay flood itself.
        post(
            &base,
            &token,
            "/api/device/push",
            json!({"env": "production", "tokens": {"alert": phone}}),
        )
        .await;
        apns.answer(&phone, 500, "InternalServerError", 1);
        assert_eq!(
            post(&base, &token, "/api/device/push/test", json!({}))
                .await
                .0,
            502
        );
        let mut statuses = Vec::new();
        for _ in 0..12 {
            statuses.push(
                post(&base, &token, "/api/device/push/test", json!({}))
                    .await
                    .0,
            );
        }
        assert!(statuses.starts_with(&[200, 200]), "{statuses:?}");
        assert_eq!(statuses.last(), Some(&429), "{statuses:?}");
        assert!(apns.seen().len() <= 10, "{}", apns.seen().len());
    }

    /// A card of a session waiting on approval `id`, as the daemon's hub keeps it.
    fn asking(id: u64, risk: &str) -> Value {
        json!({"title": "SECRET TITLE", "status": "approval", "working": false, "seq": id,
               "pending": {"id": id, "command": "SECRET COMMAND", "risk": {"level": risk}}})
    }

    /// Wait until `apns` has seen `count` pushes, and answer them.
    async fn pushes(apns: &crate::apns::mock::Apns, count: usize) -> Vec<crate::apns::mock::Seen> {
        tokio::time::timeout(Duration::from_secs(5), async {
            while apns.seen().len() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{} of {count} pushes", apns.seen().len()));
        apns.seen()
    }

    #[tokio::test]
    async fn a_daemons_attention_frame_alerts_the_devices_it_lists_and_no_others() {
        let apns = crate::apns::mock::Apns::start().await;
        let (base, hub) = relay_over(Hub {
            push: crate::push::Sender::new(Arc::default(), Some(apns.client())),
            ..Hub::default()
        })
        .await;
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        let machine = identity();
        // Three phones registered with the relay: one paired, one the machine has
        // revoked, whose certificate still logs in, and one asleep.
        let mut phones = Vec::new();
        for n in 1..=3u8 {
            let (device, token) = paired(&client, &base, &machine).await;
            let registered = client
                .post(format!("{base}/api/device/push"))
                .bearer_auth(&token)
                .json(&json!({"env": "production", "tokens": {
                    "alert": format!("a{n}").repeat(32),
                    "liveactivity": format!("b{n}").repeat(80),
                }}))
                .send()
                .await
                .unwrap();
            assert_eq!(registered.status(), 200);
            phones.push((device, token));
        }
        let asleep = client
            .post(format!("{base}/api/device/mode"))
            .bearer_auth(&phones[2].1)
            .json(&json!({"mode": "sleep"}))
            .send()
            .await
            .unwrap();
        assert_eq!(asleep.status(), 200);

        let mut socket = daemon_socket(&client, &base, &machine).await;
        socket
            .send(ClientMessage::Text(
                json!({"hello": hello("mac")}).to_string().into(),
            ))
            .await
            .unwrap();
        let listed = vec![phones[0].0.clone(), phones[2].0.clone()];
        let cards = json!({"run": "r", "cursor": 1, "cards": [
            {"id": "abc-1", "status": "approval", "working": false,
             "pending": {"id": 1, "command": "SECRET COMMAND", "risk": {"level": "low"}}},
            {"id": "abc-2", "title": "SECRET TITLE", "status": "working", "working": true},
        ]});
        let frame = crate::attention::Attention::of(&cards, listed.clone());
        let text = serde_json::to_string(&frame).unwrap();
        assert!(!text.contains("SECRET") && !text.contains("abc-"));
        socket
            .send(ClientMessage::Text(text.clone().into()))
            .await
            .unwrap();

        // The paired phone gets the alert; it and the sleeping one get the counts.
        let seen = pushes(&apns, 3).await;
        let alerts: Vec<_> = seen
            .iter()
            .filter(|seen| seen.header("apns-push-type") == "alert")
            .collect();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].token, "a1".repeat(32));
        assert_eq!(
            alerts[0].body["aps"]["alert"],
            json!({"title": "bhai", "body": "1 session needs you"})
        );
        assert_eq!(alerts[0].body["key"], frame.items[0].key);
        assert_eq!(alerts[0].body["machine"], machine.id());
        let mut live: Vec<_> = seen
            .iter()
            .filter(|seen| seen.header("apns-push-type") == "liveactivity")
            .map(|seen| seen.token.clone())
            .collect();
        live.sort();
        assert_eq!(live, ["b1".repeat(80), "b3".repeat(80)]);
        // Nothing Apple was sent says what the session is, and the revoked phone,
        // registered as it is, was sent nothing.
        for seen in &seen {
            assert!(!seen.body.to_string().contains("SECRET"));
            assert!(!seen.token.contains("a2") && !seen.token.contains("b2"));
        }
        assert_eq!(hub.push.heard(&machine.id()), Some((1, 1)));

        // The frame again changes nothing, and the link is still up for requests.
        socket.send(ClientMessage::Text(text.into())).await.unwrap();
        // A risky one wakes the sleeping phone too.
        let cards = json!({"run": "r", "cursor": 2, "cards": [
            {"id": "abc-1", "status": "approval", "working": false,
             "pending": {"id": 1, "risk": {"level": "low"}}},
            {"id": "abc-2", "status": "approval", "working": false,
             "pending": {"id": 7, "risk": {"level": "high"}}},
        ]});
        let risky = crate::attention::Attention::of(&cards, listed);
        socket
            .send(ClientMessage::Text(
                serde_json::to_string(&risky).unwrap().into(),
            ))
            .await
            .unwrap();
        let seen = pushes(&apns, 7).await;
        let mut alerted: Vec<_> = seen[3..]
            .iter()
            .filter(|seen| seen.header("apns-push-type") == "alert")
            .map(|seen| (seen.token.clone(), seen.body["key"].clone()))
            .collect();
        alerted.sort_by(|a, b| a.0.cmp(&b.0));
        let key = json!(risky.items[1].key);
        assert_eq!(
            alerted,
            [("a1".repeat(32), key.clone()), ("a3".repeat(32), key)]
        );
        assert_eq!(seen.len(), 7);
        assert!(lock(&hub.daemons).contains_key(&machine.id()));

        // A session's own link says no such thing: there the frame ends the link.
        let bearer = login(&client, &base, &machine, "laptop").await;
        let (ws_key, accept) = crate::websocket::key();
        let response = client
            .get(format!("{base}/connect?session=abc-1"))
            .bearer_auth(bearer)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", ws_key)
            .send()
            .await
            .unwrap();
        assert!(response.headers().get(crate::attention::HEADER).is_none());
        let Ok(connection) = crate::websocket::open(response, &accept).await else {
            panic!("no session WebSocket");
        };
        let mut own = connection.ws;
        own.send(ClientMessage::Text(
            serde_json::to_string(&risky).unwrap().into(),
        ))
        .await
        .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match own.next().await {
                    Some(Ok(ClientMessage::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok());
    }

    #[tokio::test]
    async fn a_daemon_says_what_waits_only_to_a_relay_that_reads_it() {
        let home = crate::tools::temp_dir();
        let machine = identity();
        let pem = machine.key.serialize_pem();
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        let cards = Arc::new(crate::hub::Hub::default());
        cards.put("abc-1", asking(1, "medium"));

        // A relay as it is now, and one from before: the same, without the header.
        let apns = crate::apns::mock::Apns::start().await;
        let (new, heard_new) = relay_over(Hub {
            push: crate::push::Sender::new(Arc::default(), Some(apns.client())),
            ..Hub::default()
        })
        .await;
        let old_hub = Arc::new(Hub::default());
        let listener = server::bind(0).await.unwrap();
        let old = format!("http://{}", listener.local_addr().unwrap());
        let app = router(Arc::clone(&old_hub)).layer(axum::middleware::map_response(
            |mut response: Response| async move {
                response.headers_mut().remove(crate::attention::HEADER);
                response
            },
        ));
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
        });

        // The phone is paired with the machine and registered with the new relay.
        let device = crate::e2e::SigningKey::generate().unwrap();
        let certificate = crate::e2e::Certificate::issue(
            &machine.signing_key().unwrap(),
            &device.public(),
            "phone",
            crate::e2e::now(),
        )
        .unwrap();
        let paired = |revoked| crate::e2e::Device {
            id: certificate.device.clone(),
            name: "phone".into(),
            key: certificate.key.clone(),
            created: certificate.created,
            revoked,
        };
        crate::e2e::save_devices(&home, &[paired(None)]).unwrap();
        let token = login_device(&client, &new, &device, &certificate)
            .await
            .unwrap();
        let registered = client
            .post(format!("{new}/api/device/push"))
            .bearer_auth(&token)
            .json(&json!({"env": "production", "tokens": {"alert": "c1".repeat(32)}}))
            .send()
            .await
            .unwrap();
        assert_eq!(registered.status(), 200);

        let mut daemons = Vec::new();
        for relay in [new.clone(), old.clone()] {
            let key = Identity {
                key: rcgen::KeyPair::from_pem(&pem).unwrap(),
            };
            let (cards, home) = (Arc::clone(&cards), home.clone());
            daemons.push(tokio::spawn(async move {
                let client = reqwest::Client::builder().http1_only().build().unwrap();
                carry_daemon(
                    &client,
                    &relay,
                    &key,
                    &hello("mac"),
                    "http://127.0.0.1:1",
                    "daemon-token",
                    &Arc::default(),
                    &Arc::new(crate::e2e::Host::new(home)),
                    &cards,
                    &|| {},
                )
                .await
            }));
        }
        // The new relay hears of the waiting session and alerts the phone.
        let seen = pushes(&apns, 1).await;
        assert_eq!(seen[0].token, "c1".repeat(32));
        assert_eq!(
            seen[0].body["key"],
            crate::attention::key(cards.run(), "abc-1", &json!(1))
        );
        assert!(!seen[0].body.to_string().contains("SECRET"));
        assert_eq!(heard_new.push.heard(&machine.id()), Some((1, 0)));

        // Revoked on the machine, the phone is told of nothing more, though the relay
        // still has its token.
        crate::e2e::save_devices(&home, &[paired(Some(crate::e2e::now()))]).unwrap();
        cards.put("abc-2", asking(1, "high"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while heard_new.push.heard(&machine.id()) != Some((2, 0)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(apns.seen().len(), 1);

        // The old relay was sent the hello and nothing else, in all that time: its
        // link is still up, where a frame it cannot read would have dropped it.
        assert_eq!(old_hub.push.heard(&machine.id()), None);
        assert!(lock(&old_hub.daemons).contains_key(&machine.id()));
        assert!(daemons.iter().all(|daemon| !daemon.is_finished()));
        for daemon in daemons {
            daemon.abort();
        }
    }

    /// A grant at `base` for the phone holding `device`, paired with `machine`.
    async fn paired_as(
        client: &reqwest::Client,
        base: &str,
        machine: &Identity,
        device: &crate::e2e::SigningKey,
    ) -> String {
        let certificate = crate::e2e::Certificate::issue(
            &machine.signing_key().unwrap(),
            &device.public(),
            "phone",
            crate::e2e::now(),
        )
        .unwrap();
        login_device(client, base, device, &certificate)
            .await
            .unwrap()
    }

    /// What `method` on `path` at `base` answers `token`, with `body` if there is one.
    async fn ask(
        client: &reqwest::Client,
        method: Method,
        base: &str,
        token: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = client
            .request(method, format!("{base}{path}"))
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn a_device_keeps_sealed_notes_that_are_its_keys_and_survive_a_restart() {
        let dir = crate::tools::temp_dir().join("data");
        let hub = |dir: &Path| Hub {
            push: crate::push::Sender::new(Arc::new(crate::store::Store::open(dir).unwrap()), None),
            ..Hub::default()
        };
        let (base, _) = relay_over(hub(&dir)).await;
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        let (machine, other_machine) = (identity(), identity());
        let phone = crate::e2e::SigningKey::generate().unwrap();
        let device = crate::e2e::device_id(&phone.public());
        let token = paired_as(&client, &base, &machine, &phone).await;
        let notes = "/api/device/notes";
        let get = async |base: &str, token: &str| {
            ask(&client, Method::GET, base, token, notes, None).await
        };
        let post = async |token: &str, body: Value| {
            ask(&client, Method::POST, &base, token, notes, Some(body)).await
        };
        let delete = async |token: &str, query: &str| {
            let path = format!("{notes}{query}");
            ask(&client, Method::DELETE, &base, token, &path, None).await
        };
        let sealed = |byte: u8, len: usize| B64.encode(vec![byte; len]);
        let (first, second) = (
            "0b0e6c1e-58b5-4d0f-9a4f-0d2b8a6f3c11",
            "7f3d2a90-1c44-4e8b-b1de-5a6c7d8e9f00",
        );

        assert_eq!(get(&base, &token).await, (200, json!({"notes": []})));
        // A note is kept under the id the phone gives it, as the bytes it sealed.
        let (status, kept) = post(&token, json!({"id": first, "ciphertext": sealed(1, 40)})).await;
        assert_eq!(status, 200);
        assert_eq!((&kept["id"], &kept["size"]), (&json!(first), &json!(40)));
        assert!(kept["updated"].as_u64().unwrap() > 0 && kept["ciphertext"].is_null());
        // The id again replaces it, and an id in capitals is the same id.
        let (status, kept) = post(
            &token,
            json!({"id": first.to_uppercase(), "ciphertext": sealed(2, 41)}),
        )
        .await;
        assert_eq!(
            (status, &kept["id"], &kept["size"]),
            (200, &json!(first), &json!(41))
        );
        assert_eq!(
            post(&token, json!({"id": second, "ciphertext": sealed(3, 1)}))
                .await
                .0,
            200
        );
        let (_, listed) = get(&base, &token).await;
        assert_eq!(
            listed["notes"],
            json!([
                {"id": first, "updated": kept["updated"], "size": 41, "ciphertext": sealed(2, 41)},
                {"id": second, "updated": listed["notes"][1]["updated"], "size": 1,
                 "ciphertext": sealed(3, 1)},
            ])
        );

        // What is no note is refused and changes nothing.
        for body in [
            json!({"id": "notes", "ciphertext": sealed(1, 8)}),
            json!({"id": "../../devices/x", "ciphertext": sealed(1, 8)}),
            json!({"id": first, "ciphertext": ""}),
            json!({"id": first, "ciphertext": "not base64!"}),
            json!({"id": first, "ciphertext": format!("{}=", sealed(1, 8))}),
            json!({"id": first}),
            json!({"ciphertext": sealed(1, 8)}),
            json!("note"),
        ] {
            let (status, answer) = post(&token, body.clone()).await;
            assert_eq!(status, 400, "{body}");
            assert!(answer["error"].is_string(), "{body}");
        }
        assert_eq!(
            post(&token, json!({"id": first, "ciphertext": sealed(1, 4097)}))
                .await
                .0,
            413
        );
        let large = client
            .post(format!("{base}{notes}"))
            .bearer_auth(&token)
            .body(vec![b' '; 16384])
            .send()
            .await
            .unwrap();
        assert_eq!(large.status(), StatusCode::PAYLOAD_TOO_LARGE);
        for query in ["", "?id=notes", "?id=..%2F..%2Fdevices"] {
            assert_eq!(delete(&token, query).await.0, 400, "{query}");
        }
        assert_eq!(get(&base, &token).await.1, listed);

        // Only a paired device keeps notes, and each its own.
        let controller = login(&client, &base, &machine, "controller").await;
        let laptop = login(&client, &base, &machine, "laptop").await;
        let note = json!({"id": second, "ciphertext": sealed(9, 9)});
        assert_eq!(get(&base, &controller).await.0, 403);
        assert_eq!(post(&controller, note.clone()).await.0, 403);
        assert_eq!(delete(&controller, &format!("?id={second}")).await.0, 403);
        for token in [laptop.as_str(), "nobody"] {
            assert_eq!(get(&base, token).await.0, 401);
            assert_eq!(post(token, note.clone()).await.0, 401);
            assert_eq!(delete(token, &format!("?id={second}")).await.0, 401);
        }
        let (stranger_id, stranger) = paired(&client, &base, &machine).await;
        assert_eq!(get(&base, &stranger).await.1, json!({"notes": []}));
        assert_eq!(
            delete(&stranger, &format!("?id={second}")).await,
            (200, json!({"deleted": false}))
        );
        assert_eq!(post(&stranger, note).await.0, 200);
        // The notes are the key's, not one machine's: the same phone logged in for
        // another machine it is paired with reads and changes the same ones.
        let elsewhere = paired_as(&client, &base, &other_machine, &phone).await;
        assert_eq!(get(&base, &elsewhere).await.1, listed);
        assert_eq!(
            delete(&elsewhere, &format!("?id={second}")).await,
            (200, json!({"deleted": true}))
        );
        assert_eq!(
            delete(&token, &format!("?id={second}")).await,
            (200, json!({"deleted": false}))
        );
        assert_eq!(
            get(&base, &token).await.1["notes"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // A device's notes are capped in bytes: a new one is refused, one it has may
        // still change, and deleting makes room.
        let full = (128 * 1024 - 41) / 4096;
        let mut ids = Vec::new();
        for _ in 0..full {
            let id = uuid::Uuid::new_v4().to_string();
            let (status, _) = post(&token, json!({"id": id, "ciphertext": sealed(4, 4096)})).await;
            assert_eq!(status, 200);
            ids.push(id);
        }
        let more = json!({"id": uuid::Uuid::new_v4().to_string(), "ciphertext": sealed(4, 4096)});
        let (status, answer) = post(&token, more.clone()).await;
        assert_eq!(status, 429);
        assert!(answer["error"].as_str().unwrap().contains("delete some"));
        assert_eq!(
            post(&token, json!({"id": ids[0], "ciphertext": sealed(5, 4096)}))
                .await
                .0,
            200
        );
        assert_eq!(
            delete(&token, &format!("?id={}", ids[1])).await.1["deleted"],
            true
        );
        assert_eq!(post(&token, more).await.0, 200);
        // It is that device's cap, not another's.
        assert_eq!(
            post(
                &stranger,
                json!({"id": first, "ciphertext": sealed(6, 4096)})
            )
            .await
            .0,
            200
        );

        // The files hold only what was sealed, each its owner's alone, and a new relay
        // reads them.
        use std::os::unix::fs::PermissionsExt as _;
        let file = dir
            .join("notes")
            .join(&device)
            .join(format!("{first}.json"));
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(file.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(on_disk["ciphertext"], sealed(2, 41));
        assert!(
            !dir.join("notes")
                .join(&device)
                .join(format!("{second}.json"))
                .exists()
        );
        assert!(dir.join("notes").join(&stranger_id).is_dir());
        let before = get(&base, &token).await.1;
        let (restarted, _) = relay_over(hub(&dir)).await;
        assert_eq!(get(&restarted, &token).await.0, 401);
        let again = paired_as(&client, &restarted, &machine, &phone).await;
        assert_eq!(get(&restarted, &again).await.1, before);
    }

    #[tokio::test]
    async fn a_device_sees_the_machines_that_still_list_it_online_or_not() {
        let dir = crate::tools::temp_dir().join("data");
        let hub = |dir: &Path| Hub {
            push: crate::push::Sender::new(Arc::new(crate::store::Store::open(dir).unwrap()), None),
            ..Hub::default()
        };
        let (base, live) = relay_over(hub(&dir)).await;
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        // One phone paired with two machines under one key, and another phone of the
        // first machine.
        let (a, b) = (identity(), identity());
        let phone = crate::e2e::SigningKey::generate().unwrap();
        let device = crate::e2e::device_id(&phone.public());
        let on_a = paired_as(&client, &base, &a, &phone).await;
        let on_b = paired_as(&client, &base, &b, &phone).await;
        let (second, other) = paired(&client, &base, &a).await;
        let machines = async |base: &str, token: &str| {
            let path = "/api/device/machines";
            let (status, answer) = ask(&client, Method::GET, base, token, path, None).await;
            assert_eq!(status, 200);
            answer["machines"].as_array().unwrap().clone()
        };
        // What `token` sees once it is `wanted`, as (machine, online, waiting, working).
        let until = async |token: &str, wanted: Vec<(String, bool, Value, Value)>| {
            let seen = async || -> Vec<(String, bool, Value, Value)> {
                machines(&base, token)
                    .await
                    .iter()
                    .map(|m| {
                        (
                            m["machine"].as_str().unwrap().to_string(),
                            m["online"].as_bool().unwrap(),
                            m["waiting"].clone(),
                            m["working"].clone(),
                        )
                    })
                    .collect()
            };
            let mut wanted = wanted;
            wanted.sort_by(|x, y| x.0.cmp(&y.0));
            let reached = tokio::time::timeout(Duration::from_secs(5), async {
                while seen().await != wanted {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(reached.is_ok(), "{:?} is not {wanted:?}", seen().await);
        };
        let linked = async |machine: &Identity| {
            let mut socket = daemon_socket(&client, &base, machine).await;
            socket
                .send(ClientMessage::Text(
                    json!({"hello": hello("mac")}).to_string().into(),
                ))
                .await
                .unwrap();
            socket
        };
        let frame = |waiting: u64, working: usize, devices: &[&String]| {
            let mut cards: Vec<Value> = (0..waiting)
                .map(|n| {
                    json!({"id": format!("w-{n}"), "status": "approval", "working": false,
                       "pending": {"id": n}})
                })
                .collect();
            cards
                .extend((0..working).map(
                    |n| json!({"id": format!("b-{n}"), "status": "working", "working": true}),
                ));
            let cards = json!({"run": "r", "cursor": 1, "cards": cards});
            let devices = devices.iter().map(|id| id.to_string()).collect();
            let frame = crate::attention::Attention::of(&cards, devices);
            ClientMessage::Text(serde_json::to_string(&frame).unwrap().into())
        };
        let (id_a, id_b) = (a.id(), b.id());
        let n = |count: u64| json!(count);

        // A certificate alone shows nothing: a machine is seen on its own word, and a
        // linked machine that has not said who is paired has given none.
        let mut socket_a = linked(&a).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !lock(&live.daemons).contains_key(&id_a) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(machines(&base, &on_a).await.is_empty());

        // Each machine's frame lists its devices, and each device sees the machines
        // that list it, under whichever of its grants.
        let started = crate::e2e::now();
        socket_a
            .send(frame(1, 2, &[&device, &second]))
            .await
            .unwrap();
        until(&on_a, vec![(id_a.clone(), true, n(1), n(2))]).await;
        let mut socket_b = linked(&b).await;
        socket_b.send(frame(0, 3, &[&device])).await.unwrap();
        let both = vec![
            (id_a.clone(), true, n(1), n(2)),
            (id_b.clone(), true, n(0), n(3)),
        ];
        until(&on_a, both.clone()).await;
        until(&on_b, both).await;
        until(&other, vec![(id_a.clone(), true, n(1), n(2))]).await;
        let seen = machines(&base, &on_a).await[0]["last_seen"]
            .as_u64()
            .unwrap();
        assert!((started..=crate::e2e::now()).contains(&seen));
        // The counts follow the frames.
        socket_a
            .send(frame(0, 0, &[&device, &second]))
            .await
            .unwrap();
        until(&other, vec![(id_a.clone(), true, n(0), n(0))]).await;

        // Revoked on the first machine, the phone no longer sees it, by either grant,
        // though its certificate for it still logs in. The other phone still does.
        socket_a.send(frame(4, 0, &[&second])).await.unwrap();
        until(&other, vec![(id_a.clone(), true, n(4), n(0))]).await;
        until(&on_a, vec![(id_b.clone(), true, n(0), n(3))]).await;
        until(&on_b, vec![(id_b.clone(), true, n(0), n(3))]).await;
        let again = paired_as(&client, &base, &a, &phone).await;
        until(&again, vec![(id_b.clone(), true, n(0), n(3))]).await;

        // A machine whose daemon is gone is offline, last seen when its link went, and
        // its counts are no longer known.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let dropped = crate::e2e::now();
        socket_b.close(None).await.unwrap();
        until(&on_b, vec![(id_b.clone(), false, Value::Null, Value::Null)]).await;
        let gone = machines(&base, &on_b).await[0]["last_seen"]
            .as_u64()
            .unwrap();
        assert!(gone >= dropped && gone > seen, "{gone} {dropped} {seen}");

        // Only a paired device asks.
        let controller = login(&client, &base, &a, "controller").await;
        let laptop = login(&client, &base, &a, "laptop").await;
        let path = "/api/device/machines";
        for (token, status) in [
            (&controller, 403),
            (&laptop, 401),
            (&"nobody".to_string(), 401),
        ] {
            assert_eq!(
                ask(&client, Method::GET, &base, token, path, None).await.0,
                status
            );
        }

        // Nothing was written at any frame: the file comes with the flush, private,
        // and a relay started again knows the machine as it was then.
        use std::os::unix::fs::PermissionsExt as _;
        let file = dir.join("machines").join(format!("{id_b}.json"));
        assert!(!file.exists());
        live.push.store.flush().unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let (restarted, _) = relay_over(hub(&dir)).await;
        let token = paired_as(&client, &restarted, &a, &phone).await;
        assert_eq!(
            machines(&restarted, &token).await,
            [json!({"machine": id_b, "online": false, "last_seen": gone,
                    "waiting": null, "working": null})]
        );

        // Without `--data` a relay started again knows no machine until it links.
        let (memory, _) = relay_over(Hub::default()).await;
        let token = paired_as(&client, &memory, &b, &phone).await;
        assert!(machines(&memory, &token).await.is_empty());
        drop(socket_a);
    }

    #[tokio::test]
    async fn the_page_is_served_in_files_under_a_policy_with_nothing_inline() {
        let (base, _) = relay_over(Hub::default()).await;
        let client = reqwest::Client::builder().http1_only().build().unwrap();
        for (path, kind, has) in [
            ("/", "text/html", "/static/remote.js"),
            ("/static/remote.js", "text/javascript", "indexedDB"),
            ("/static/remote.css", "text/css", "color-scheme"),
            ("/static/jsQR.js", "text/javascript", "jsQR"),
        ] {
            let response = client.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(response.status(), 200, "{path}");
            let headers = response.headers().clone();
            assert!(
                headers[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with(kind),
                "{path}"
            );
            assert_eq!(headers[header::CONTENT_SECURITY_POLICY], CSP, "{path}");
            assert_eq!(headers["x-content-type-options"], "nosniff", "{path}");
            assert!(response.text().await.unwrap().contains(has), "{path}");
        }
        // Nothing may run or be styled from the markup, load from elsewhere, or post a
        // form, which would put a pasted key in a URL.
        assert!(!CSP.contains("unsafe") && !CSP.contains("data:") && !CSP.contains('*'));
        for directive in [
            "default-src 'none'",
            "script-src 'self'",
            "style-src 'self'",
            "form-action 'none'",
        ] {
            assert!(CSP.split("; ").any(|part| part == directive), "{directive}");
        }
        let page = include_str!("../assets/remote.html");
        assert!(
            !page.contains("<style") && !page.contains(" style=") && !page.contains("<script>")
        );
        // The page keeps its key where it cannot be read back, and no longer hands it on.
        let script = include_str!("../assets/remote.js");
        assert!(!script.contains("localStorage.setItem") && !script.contains("qrcode("));
        for gone in [
            "/static/qrcode-generator.js",
            "/static/qrcode-generator.LICENSE",
        ] {
            let response = client.get(format!("{base}{gone}")).send().await.unwrap();
            assert_eq!(response.status(), 404, "{gone}");
        }
    }
}
