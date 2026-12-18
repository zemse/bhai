//! Sending to Apple's push service as a provider with a token: an ES256 JWT signed with
//! the team's `.p8` key, over HTTP/2.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as B64};
use serde_json::{Value, json};

use crate::e2e::SigningKey;
use crate::store::{Environment, Kind, Token};

const PRODUCTION: &str = "https://api.push.apple.com";
const SANDBOX: &str = "https://api.sandbox.push.apple.com";
/// Apple refuses a provider token older than an hour, and a provider that makes a new
/// one more often than every 20 minutes. One is kept for 50.
const TOKEN_LIFE: u64 = 50 * 60;
const TOKEN_REFRESH: u64 = 20 * 60;
const TIMEOUT: Duration = Duration::from_secs(10);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// `bhai relay --apns-key ... --apns-key-id ... --apns-team ... --apns-topic ...`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The `.p8` file from the developer account.
    pub key: PathBuf,
    pub key_id: String,
    pub team: String,
    /// The app's bundle id.
    pub topic: String,
}

/// One push: what it says, what it replaces on the lock screen, when Apple may stop
/// trying to deliver it (Unix seconds, 0 for at once or never), and whether it is sent
/// at once (priority 10) or when the phone finds it convenient (5).
pub(crate) struct Notification {
    pub payload: Value,
    pub collapse: Option<String>,
    pub expires: u64,
    pub urgent: bool,
}

/// What became of a push.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Sent,
    /// Apple no longer knows the token: forget it.
    Gone,
    /// Apple's status and reason.
    Refused(u16, String),
    Unreachable(String),
}

pub(crate) struct Client {
    http: reqwest::Client,
    key: SigningKey,
    key_id: String,
    team: String,
    topic: String,
    sandbox: String,
    production: String,
    /// The provider token in use, and when it was made.
    token: Mutex<Option<(u64, String)>>,
}

/// The PKCS#8 document inside a `.p8` file.
fn pkcs8(pem: &str) -> Result<Vec<u8>> {
    if !pem.contains("-----BEGIN PRIVATE KEY-----") {
        bail!("not a PKCS#8 private key in PEM");
    }
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("-----"))
        .collect();
    STANDARD.decode(body).context("not a PEM body")
}

/// Whether `value` is what an id from the developer account looks like.
fn plain(value: &str, extra: &[char]) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

impl Client {
    /// The client `config` describes. The key file must be the owner's alone.
    pub fn load(config: &Config) -> Result<Self> {
        let pem = private(&config.key)?;
        let http = reqwest::Client::builder().timeout(TIMEOUT).build()?;
        Self::new(http, &pem, config).with_context(|| format!("{}", config.key.display()))
    }

    fn new(http: reqwest::Client, pem: &str, config: &Config) -> Result<Self> {
        if !plain(&config.key_id, &[]) || !plain(&config.team, &[]) {
            bail!("the APNs key id and team id are letters and digits");
        }
        if !plain(&config.topic, &['.', '-']) {
            bail!("the APNs topic is the app's bundle id");
        }
        Ok(Self {
            http,
            key: SigningKey::from_pkcs8(&pkcs8(pem)?)?,
            key_id: config.key_id.clone(),
            team: config.team.clone(),
            topic: config.topic.clone(),
            sandbox: SANDBOX.to_string(),
            production: PRODUCTION.to_string(),
            token: Mutex::default(),
        })
    }

    /// A line for the relay's start: who it sends as, never the key.
    pub fn describe(&self) -> String {
        format!(
            "topic {}, team {}, key {}",
            self.topic, self.team, self.key_id
        )
    }

    /// The provider token for `now`: the one in use while it is under [`TOKEN_LIFE`]
    /// old, else a new one.
    fn bearer(&self, now: u64) -> Result<String> {
        let mut token = lock(&self.token);
        if let Some((made, token)) = &*token
            && now.saturating_sub(*made) < TOKEN_LIFE
            && *made <= now
        {
            return Ok(token.clone());
        }
        let header = json!({"alg": "ES256", "kid": self.key_id});
        let claims = json!({"iss": self.team, "iat": now});
        let signed = format!(
            "{}.{}",
            B64.encode(header.to_string()),
            B64.encode(claims.to_string())
        );
        let signature = self.key.sign(signed.as_bytes())?;
        let jwt = format!("{signed}.{}", B64.encode(signature));
        *token = Some((now, jwt.clone()));
        Ok(jwt)
    }

    /// Forget the provider token if Apple could accept a new one already.
    fn expire(&self, now: u64) -> bool {
        let mut token = lock(&self.token);
        let old = token
            .as_ref()
            .is_some_and(|(made, _)| now.saturating_sub(*made) >= TOKEN_REFRESH);
        if old {
            *token = None;
        }
        old
    }

    fn topic(&self, kind: Kind) -> String {
        match kind {
            Kind::Alert => self.topic.clone(),
            Kind::Voip => format!("{}.voip", self.topic),
            Kind::Liveactivity => format!("{}.push-type.liveactivity", self.topic),
        }
    }

    /// Send `notification` to one token of `kind`.
    pub async fn send(&self, to: &Token, kind: Kind, notification: &Notification) -> Delivery {
        // A token is part of the URL; one that is not hex was never Apple's.
        if !Token::shaped(&to.token) {
            return Delivery::Gone;
        }
        let mut delivery = self.attempt(to, kind, notification).await;
        if matches!(&delivery, Delivery::Refused(403, reason) if reason == "ExpiredProviderToken")
            && self.expire(crate::e2e::now())
        {
            delivery = self.attempt(to, kind, notification).await;
        }
        delivery
    }

    async fn attempt(&self, to: &Token, kind: Kind, notification: &Notification) -> Delivery {
        let bearer = match self.bearer(crate::e2e::now()) {
            Ok(bearer) => bearer,
            Err(error) => return Delivery::Unreachable(error.to_string()),
        };
        let host = match to.env {
            Environment::Sandbox => &self.sandbox,
            Environment::Production => &self.production,
        };
        let push_type = match kind {
            Kind::Alert => "alert",
            Kind::Voip => "voip",
            Kind::Liveactivity => "liveactivity",
        };
        let mut request = self
            .http
            .post(format!("{host}/3/device/{}", to.token))
            .header("authorization", format!("bearer {bearer}"))
            .header("apns-topic", self.topic(kind))
            .header("apns-push-type", push_type)
            .header(
                "apns-priority",
                if notification.urgent { "10" } else { "5" },
            )
            .header("apns-expiration", notification.expires.to_string())
            .json(&notification.payload);
        if let Some(collapse) = &notification.collapse {
            request = request.header("apns-collapse-id", collapse);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => return Delivery::Unreachable(error.without_url().to_string()),
        };
        let status = response.status().as_u16();
        if status == 200 {
            return Delivery::Sent;
        }
        let reason = response
            .json::<Value>()
            .await
            .ok()
            .and_then(|body| body["reason"].as_str().map(str::to_string))
            .unwrap_or_default();
        match (status, reason.as_str()) {
            (410, _) | (400, "BadDeviceToken") => Delivery::Gone,
            _ => Delivery::Refused(status, reason),
        }
    }
}

/// A file only its owner can read, as text.
fn private(path: &Path) -> Result<String> {
    use std::io::Read as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        bail!(
            "{} must be a regular file readable only by you (chmod 600)",
            path.display()
        );
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// A stand-in for Apple's service, and a client that sends to it.
#[cfg(test)]
pub(crate) mod mock {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::extract::{Path as RoutePath, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse as _;
    use axum::routing::post;
    use axum::{Json, Router};

    use super::*;

    /// One request as the service got it.
    #[derive(Clone, Debug)]
    pub(crate) struct Seen {
        pub token: String,
        pub headers: HashMap<String, String>,
        pub body: Value,
    }

    impl Seen {
        pub fn header(&self, name: &str) -> &str {
            self.headers.get(name).map_or("", String::as_str)
        }
    }

    #[derive(Default)]
    struct Service {
        seen: Mutex<Vec<Seen>>,
        /// What a token is answered instead of 200, as many times as it says.
        answers: Mutex<HashMap<String, (u16, String, usize)>>,
    }

    pub(crate) struct Apns {
        pub base: String,
        /// The public half of the key its clients sign with.
        pub public: Vec<u8>,
        pem: String,
        service: Arc<Service>,
    }

    pub(crate) const CONFIG: (&str, &str, &str) = ("KEY1234567", "TEAM123456", "in.example.app");

    async fn receive(
        State(service): State<Arc<Service>>,
        RoutePath(token): RoutePath<String>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        let headers = headers
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string(),
                    value.to_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        lock(&service.seen).push(Seen {
            token: token.clone(),
            headers,
            body,
        });
        let mut answers = lock(&service.answers);
        let Some((status, reason, left)) = answers.get_mut(&token) else {
            return StatusCode::OK.into_response();
        };
        let answer = (
            StatusCode::from_u16(*status).unwrap(),
            Json(json!({"reason": reason})),
        )
            .into_response();
        *left -= 1;
        if *left == 0 {
            answers.remove(&token);
        }
        answer
    }

    impl Apns {
        pub async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let service = Arc::new(Service::default());
            let app = Router::new()
                .route("/3/device/{token}", post(receive))
                .with_state(Arc::clone(&service));
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let pem = rcgen::KeyPair::generate().unwrap().serialize_pem();
            let public = SigningKey::from_pkcs8(&pkcs8(&pem).unwrap())
                .unwrap()
                .public();
            Self {
                base,
                public,
                pem,
                service,
            }
        }

        /// A client whose two hosts are both this service, speaking HTTP/2 in the clear.
        pub fn client(&self) -> Client {
            let http = reqwest::Client::builder()
                .http2_prior_knowledge()
                .timeout(TIMEOUT)
                .build()
                .unwrap();
            let (key_id, team, topic) = CONFIG;
            let config = Config {
                key: PathBuf::new(),
                key_id: key_id.into(),
                team: team.into(),
                topic: topic.into(),
            };
            let mut client = Client::new(http, &self.pem, &config).unwrap();
            client.sandbox = format!("{}/sandbox", self.base);
            client.production = self.base.clone();
            client
        }

        /// Answer the next `times` pushes to `token` with `status` and `reason`.
        pub fn answer(&self, token: &str, status: u16, reason: &str, times: usize) {
            lock(&self.service.answers).insert(token.into(), (status, reason.into(), times));
        }

        pub fn seen(&self) -> Vec<Seen> {
            lock(&self.service.seen).clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(n: u8, env: Environment) -> Token {
        Token {
            token: format!("{n:02x}").repeat(32),
            env,
        }
    }

    fn hello() -> Notification {
        Notification {
            payload: json!({"aps": {"alert": {"title": "bhai", "body": "hello"}}}),
            collapse: Some("c-1".into()),
            expires: 1234,
            urgent: true,
        }
    }

    /// The claims of a provider token, once its signature holds under `public`.
    fn claims(jwt: &str, public: &[u8]) -> (Value, Value) {
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signed = format!("{}.{}", parts[0], parts[1]);
        let signature = B64.decode(parts[2]).unwrap();
        assert_eq!(signature.len(), 64);
        assert!(crate::e2e::verify(public, signed.as_bytes(), &signature));
        let part = |text: &str| serde_json::from_slice(&B64.decode(text).unwrap()).unwrap();
        (part(parts[0]), part(parts[1]))
    }

    #[tokio::test]
    async fn a_push_is_signed_as_the_team_and_addressed_by_its_kind() {
        let apns = mock::Apns::start().await;
        let client = apns.client();
        let phone = token(1, Environment::Production);
        for kind in [Kind::Alert, Kind::Voip, Kind::Liveactivity] {
            assert_eq!(client.send(&phone, kind, &hello()).await, Delivery::Sent);
        }
        let seen = apns.seen();
        let (_, team, bundle) = mock::CONFIG;
        let topics: Vec<(&str, &str)> = seen
            .iter()
            .map(|seen| (seen.header("apns-push-type"), seen.header("apns-topic")))
            .collect();
        assert_eq!(
            topics,
            [
                ("alert", bundle),
                ("voip", "in.example.app.voip"),
                ("liveactivity", "in.example.app.push-type.liveactivity"),
            ]
        );
        let first = &seen[0];
        assert_eq!(first.token, phone.token);
        assert_eq!(first.header("apns-collapse-id"), "c-1");
        assert_eq!(first.header("apns-expiration"), "1234");
        assert_eq!(first.header("apns-priority"), "10");
        assert_eq!(first.body["aps"]["alert"]["body"], "hello");
        let jwt = first
            .header("authorization")
            .strip_prefix("bearer ")
            .unwrap();
        let (header, claims) = claims(jwt, &apns.public);
        assert_eq!(header, json!({"alg": "ES256", "kid": "KEY1234567"}));
        assert_eq!(claims["iss"], team);
        assert!(crate::e2e::now().abs_diff(claims["iat"].as_u64().unwrap()) < 60);
        // One provider token serves them all.
        assert!(
            seen.iter()
                .all(|seen| seen.header("authorization") == first.header("authorization"))
        );
        // A sandbox token goes to the sandbox host; the mock has no such route.
        let sandbox = client
            .send(&token(1, Environment::Sandbox), Kind::Alert, &hello())
            .await;
        assert_eq!(sandbox, Delivery::Refused(404, String::new()));
    }

    #[test]
    fn a_provider_token_is_kept_for_fifty_minutes() {
        let pem = rcgen::KeyPair::generate().unwrap().serialize_pem();
        let config = Config {
            key: PathBuf::new(),
            key_id: "KEY1234567".into(),
            team: "TEAM123456".into(),
            topic: "in.example.app".into(),
        };
        let client = Client::new(reqwest::Client::new(), &pem, &config).unwrap();
        let first = client.bearer(1000).unwrap();
        assert_eq!(client.bearer(1000 + TOKEN_LIFE - 1).unwrap(), first);
        let second = client.bearer(1000 + TOKEN_LIFE).unwrap();
        assert_ne!(second, first);
        let (_, claims) = claims(&second, &client.key.public());
        assert_eq!(claims["iat"], 1000 + TOKEN_LIFE);
        // Apple takes a new one only every 20 minutes, so a young one is not thrown away.
        let made = 1000 + TOKEN_LIFE;
        assert!(!client.expire(made + TOKEN_REFRESH - 1));
        assert_eq!(client.bearer(made + TOKEN_REFRESH - 1).unwrap(), second);
        assert!(client.expire(made + TOKEN_REFRESH));
        assert_ne!(client.bearer(made + TOKEN_REFRESH).unwrap(), second);

        for (key_id, team, topic) in [
            ("KEY 1", "TEAM123456", "in.example.app"),
            ("KEY1234567", "", "in.example.app"),
            ("KEY1234567", "TEAM123456", "in.example/app"),
        ] {
            let config = Config {
                key: PathBuf::new(),
                key_id: key_id.into(),
                team: team.into(),
                topic: topic.into(),
            };
            assert!(Client::new(reqwest::Client::new(), &pem, &config).is_err());
        }
        assert!(Client::new(reqwest::Client::new(), "not a key", &config).is_err());
    }

    #[tokio::test]
    async fn apples_refusals_say_whether_the_token_is_gone() {
        let apns = mock::Apns::start().await;
        let client = apns.client();
        let phone = |n| token(n, Environment::Production);
        apns.answer(&phone(1).token, 410, "Unregistered", 1);
        apns.answer(&phone(2).token, 400, "BadDeviceToken", 1);
        apns.answer(&phone(3).token, 400, "DeviceTokenNotForTopic", 1);
        apns.answer(&phone(4).token, 429, "TooManyRequests", 1);
        apns.answer(&phone(5).token, 403, "ExpiredProviderToken", 1);
        let send = async |n| client.send(&phone(n), Kind::Alert, &hello()).await;
        assert_eq!(send(1).await, Delivery::Gone);
        assert_eq!(send(2).await, Delivery::Gone);
        assert_eq!(
            send(3).await,
            Delivery::Refused(400, "DeviceTokenNotForTopic".into())
        );
        assert_eq!(
            send(4).await,
            Delivery::Refused(429, "TooManyRequests".into())
        );
        // A young provider token Apple calls expired is not replaced: Apple would
        // refuse the new one too.
        assert_eq!(
            send(5).await,
            Delivery::Refused(403, "ExpiredProviderToken".into())
        );
        // An old one is, and the push goes again under the new one.
        let stale = {
            let mut token = lock(&client.token);
            let (made, jwt) = token.as_mut().unwrap();
            *made -= TOKEN_REFRESH;
            jwt.clone()
        };
        apns.answer(&phone(5).token, 403, "ExpiredProviderToken", 1);
        assert_eq!(send(5).await, Delivery::Sent);
        let last = apns.seen().pop().unwrap();
        assert_ne!(last.header("authorization"), format!("bearer {stale}"));
        // A token that is not hex never reaches the URL.
        let odd = Token {
            token: "../../3/device/x".into(),
            env: Environment::Production,
        };
        let before = apns.seen().len();
        assert_eq!(
            client.send(&odd, Kind::Alert, &hello()).await,
            Delivery::Gone
        );
        assert_eq!(apns.seen().len(), before);
        // No service at all.
        let mut nowhere = apns.client();
        nowhere.production = "http://127.0.0.1:1".into();
        assert!(matches!(
            nowhere.send(&phone(1), Kind::Alert, &hello()).await,
            Delivery::Unreachable(_)
        ));
    }

    #[test]
    fn the_key_file_must_be_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = crate::tools::temp_dir();
        let path = dir.join("AuthKey_TEST.p8");
        std::fs::write(&path, rcgen::KeyPair::generate().unwrap().serialize_pem()).unwrap();
        let config = Config {
            key: path.clone(),
            key_id: "KEY1234567".into(),
            team: "TEAM123456".into(),
            topic: "in.example.app".into(),
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Client::load(&config).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let client = Client::load(&config).unwrap();
        assert_eq!(
            client.describe(),
            "topic in.example.app, team TEAM123456, key KEY1234567"
        );
        assert_eq!(
            (client.sandbox.as_str(), client.production.as_str()),
            (SANDBOX, PRODUCTION)
        );
    }
}
