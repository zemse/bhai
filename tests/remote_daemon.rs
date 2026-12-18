//! Two machines' `bhai daemon`s on one relay, all real binaries on a fake Responses
//! backend: a phone's controller starts, prompts, lists and stops sessions on its own
//! machine and sees nothing of the other's, and a `--rc` session on the same relay is
//! carried by the daemon rather than its own link.
//!
//! `BHAI_TEST_BASE_URL` only moves the backend in a debug build, so these only run there.
#![cfg(debug_assertions)]

#[path = "support/temp_root.rs"]
mod temp_root;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(60);
/// A JWT whose `exp` is 2100-01-01, so auth never tries to refresh it.
const ACCESS_TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDB9.c2ln";

/// Answers `/codex/responses` from a queue, one SSE reply each.
#[derive(Default)]
struct Fake {
    replies: Mutex<VecDeque<String>>,
}

/// Queued in place of a reply: the fake never answers that call, so the turn stays on it.
const HANG: &str = "hang";

async fn responses(State(fake): State<Arc<Fake>>) -> Response {
    let reply = fake.replies.lock().unwrap().pop_front();
    match reply {
        Some(sse) if sse == HANG => std::future::pending().await,
        Some(sse) => ([(header::CONTENT_TYPE, "text/event-stream")], sse).into_response(),
        None => (StatusCode::BAD_REQUEST, "the fake has no reply queued").into_response(),
    }
}

async fn serve_fake(fake: Arc<Fake>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/codex/responses", post(responses))
        .route(
            "/codex/models",
            get(|| async { axum::Json(json!({"models": []})) }),
        )
        .route("/wham/usage", get(|| async { axum::Json(json!({})) }))
        .with_state(fake);
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}")
}

/// The model saying `text`.
fn says(text: &str) -> String {
    [
        json!({ "type": "response.output_text.delta", "delta": text }),
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }]
            }
        }),
        json!({
            "type": "response.completed",
            "response": { "output": [], "usage": { "input_tokens": 120, "output_tokens": 7 } }
        }),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect()
}

/// The model calling tool `name` with `arguments`.
fn calls(name: &str, arguments: Value) -> String {
    [
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "name": name,
                "call_id": format!("call_{name}"),
                "arguments": arguments.to_string()
            }
        }),
        json!({
            "type": "response.completed",
            "response": { "output": [], "usage": { "input_tokens": 120, "output_tokens": 7 } }
        }),
    ]
    .iter()
    .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
    .collect()
}

/// A scratch tree under the real /tmp: terminal sockets live under HOME and must fit in
/// sun_path, which the macOS temp dir is too deep for. Every process started in it is
/// killed with it, sessions the daemons started included.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let tmp = Path::new("/tmp").canonicalize().unwrap();
        let dir = tmp.join(format!(
            "bd-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::process::Command::new("pkill")
            .args(["-KILL", "-f"])
            .arg(&self.0)
            .status();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One machine: a home with a Codex login the fake accepts, `[remote]` pointing at the
/// relay, and a project under the allowed root.
struct Machine {
    home: PathBuf,
    codex: PathBuf,
}

impl Machine {
    fn new(dir: &Path, relay: &str) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let (home, codex) = (dir.join("home"), dir.join("codex"));
        for d in [
            &home,
            &codex,
            &home.join("work/proj"),
            &home.join(".config/bhai"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        let auth = json!({ "tokens": { "access_token": ACCESS_TOKEN, "account_id": "acct" } });
        std::fs::write(codex.join("auth.json"), auth.to_string()).unwrap();
        std::fs::write(codex.join("config.toml"), "model = \"gpt-5.5\"\n").unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::fs::write(
            home.join(".config/bhai/config.toml"),
            format!(
                "websocket = false\ntitle = false\n[remote]\nroots = [\"~/work\"]\nrelay = \"{relay}\"\n"
            ),
        )
        .unwrap();
        Self { home, codex }
    }

    /// The machine key, made here so the test can sign as this machine's phone.
    fn key(&self) -> bhai::relay::Identity {
        bhai::relay::Identity::load(&self.home.join(".bhai/control-key.pem")).unwrap()
    }

    fn command(&self, backend: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bhai"));
        command
            .args(args)
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("CODEX_HOME", &self.codex)
            .env("BHAI_TEST_BASE_URL", backend)
            .env("BHAI_NO_DAEMON", "1")
            // The daemon reads its sessions' PATH from this shell, not the user's own.
            .env("SHELL", "/bin/sh")
            .env_remove("BHAI_MODEL")
            .env_remove("BHAI_MODE")
            .env_remove("BHAI_EFFORT")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }
}

/// Start `command` and wait for a stderr line starting with `prefix`; answers the rest
/// of that line and every line before it, and keeps stderr drained.
async fn until_line(mut command: Command, prefix: &str) -> (Child, String, Vec<String>) {
    let mut child = command.spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut before = Vec::new();
    let found = timeout(WAIT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(rest) = line.strip_prefix(prefix) {
                return Some(rest.to_string());
            }
            before.push(line);
        }
        None
    })
    .await
    .ok()
    .flatten();
    let Some(rest) = found else {
        panic!("no `{prefix}` line:\n{}", before.join("\n"));
    };
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    (child, rest, before)
}

/// A phone signed in as one machine.
struct Phone {
    http: reqwest::Client,
    relay: String,
    token: String,
}

impl Phone {
    async fn new(relay: &str, key: &bhai::relay::Identity) -> Self {
        let http = reqwest::Client::new();
        let token = bhai::relay::login(&http, relay, key, "controller")
            .await
            .unwrap();
        Self {
            http,
            relay: relay.to_string(),
            token,
        }
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let response = self
            .http
            .get(format!("{}{path}", self.relay))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        (
            response.status(),
            response.json().await.unwrap_or(Value::Null),
        )
    }

    async fn post(&self, path: &str, request: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut sent = self
            .http
            .post(format!("{}{path}", self.relay))
            .bearer_auth(&self.token)
            .json(&body);
        if let Some(id) = request {
            sent = sent.header("x-bhai-request-id", id);
        }
        let response = sent.send().await.unwrap();
        (
            response.status(),
            response.json().await.unwrap_or(Value::Null),
        )
    }

    async fn sessions(&self) -> Value {
        let (status, listed) = self.get("/api/sessions").await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        listed
    }

    fn ids(listed: &Value) -> Vec<String> {
        listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Wait until `check` holds of the listed sessions.
    async fn until(&self, what: &str, check: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        let done = timeout(WAIT, async {
            loop {
                last = self.sessions().await;
                if check(&last) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(done.is_ok(), "{what}: {last}");
        last
    }

    async fn start(&self, folder: &str, prompt: Option<&str>) -> (StatusCode, Value) {
        let request = uuid::Uuid::new_v4().to_string();
        let mut body = json!({ "folder": folder });
        if let Some(prompt) = prompt {
            body["prompt"] = json!(prompt);
        }
        self.post("/api/sessions", Some(&request), body).await
    }
}

#[tokio::test]
async fn phones_start_prompt_and_stop_sessions_on_their_own_machine_only() {
    let scratch = Scratch::new();
    let fake = Arc::new(Fake::default());
    let backend = serve_fake(Arc::clone(&fake)).await;

    let relay_home = scratch.0.join("relay");
    std::fs::create_dir_all(&relay_home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_bhai"));
    command
        .args(["relay", "127.0.0.1:0"])
        .env("HOME", &relay_home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let (_relay, rest, _) = until_line(command, "bhai: relay on ").await;
    let relay = format!("http://{}", rest.split_whitespace().next().unwrap());

    let a = Machine::new(&scratch.0.join("a"), &relay);
    let b = Machine::new(&scratch.0.join("b"), &relay);
    let (phone_a, phone_b) = (
        Phone::new(&relay, &a.key()).await,
        Phone::new(&relay, &b.key()).await,
    );
    let (_daemon_a, _, _) =
        until_line(a.command(&backend, &["daemon", "run"]), "bhai: daemon on ").await;
    let (_daemon_b, _, _) =
        until_line(b.command(&backend, &["daemon", "run"]), "bhai: daemon on ").await;
    for phone in [&phone_a, &phone_b] {
        let listed = phone
            .until("daemon online", |l| l["daemon"]["online"] == true)
            .await;
        assert!(listed["daemon"]["version"].is_string());
        assert_eq!(Phone::ids(&listed), Vec::<String>::new());
    }

    // Start with a prompt, see the reply, and find it listed as minimised.
    fake.replies
        .lock()
        .unwrap()
        .push_back(says("hello from the fake"));
    let (status, started) = phone_a.start("~/work/proj/", Some("say hello")).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert!(started.get("prompt_error").is_none(), "{started}");
    let id = started["id"].as_str().unwrap().to_string();
    let listed = phone_a
        .until("listed", |l| Phone::ids(l).contains(&id))
        .await;
    let row = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(row["via"], "daemon");
    assert_eq!(row["attached"], false);
    assert_eq!(
        row["project"],
        a.home
            .join("work/proj")
            .canonicalize()
            .unwrap()
            .display()
            .to_string()
    );
    let replied = timeout(WAIT, async {
        loop {
            let (status, snapshot) = phone_a.get(&format!("/api/sessions/{id}/snapshot")).await;
            if status == StatusCode::OK && snapshot.to_string().contains("hello from the fake") {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    assert!(replied.is_ok(), "no reply reached the session");
    let (status, index) = phone_a
        .get(&format!("/api/sessions/{id}/transcript/index"))
        .await;
    assert_eq!(status, StatusCode::OK, "{index}");
    let last = index["turns"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["final"], "hello from the fake", "{index}");
    let n = last["items"].as_array().unwrap().last().unwrap()["n"].clone();
    let (status, item) = phone_a
        .get(&format!("/api/sessions/{id}/transcript/item?n={n}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{item}");
    assert_eq!(item["n"], n);
    assert!(
        String::from_utf8(
            std::process::Command::new(env!("CARGO_BIN_EXE_bhai"))
                .args(["ls", "minimised"])
                .env("HOME", &a.home)
                .output()
                .unwrap()
                .stdout
        )
        .unwrap()
        .contains(&id),
        "bhai ls minimised on the machine lists it"
    );

    // Folders outside the roots, and asks for bypass, are refused.
    let outside = scratch.0.join("a/outside").display().to_string();
    let (status, refused) = phone_a.start(&outside, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert!(refused["error"].is_string());
    let request = uuid::Uuid::new_v4().to_string();
    let (status, _) = phone_a
        .post(
            "/api/sessions",
            Some(&request),
            json!({"folder": "~/work/proj", "mode": "bypass"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, folders) = phone_a.get("/api/folders").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        folders["roots"],
        json!([a.home.join("work").canonicalize().unwrap()])
    );

    // B's phone sees and reaches nothing of A's, and A's phone nothing of B's.
    let (status, other) = phone_b.start("~/work/proj", None).await;
    assert_eq!(status, StatusCode::OK, "{other}");
    let other = other["id"].as_str().unwrap().to_string();
    let theirs = phone_b
        .until("B's own", |l| Phone::ids(l).contains(&other))
        .await;
    assert!(!Phone::ids(&theirs).contains(&id), "{theirs}");
    assert!(!Phone::ids(&phone_a.sessions().await).contains(&other));
    let (status, _) = phone_b.get(&format!("/api/sessions/{id}/state")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = phone_b
        .post(&format!("/api/sessions/{id}/stop"), None, json!({}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No grant, no start or stop.
    let anonymous = reqwest::Client::new();
    for path in [
        "/api/sessions".to_string(),
        format!("/api/sessions/{id}/stop"),
    ] {
        let status = anonymous
            .post(format!("{relay}{path}"))
            .header("x-bhai-request-id", uuid::Uuid::new_v4().to_string())
            .json(&json!({"folder": "~/work/proj"}))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
    }

    // A --rc session on the relay the daemon is linked to leaves remote control to it:
    // listed once, by the daemon, and driven through it.
    let running: Value =
        serde_json::from_slice(&std::fs::read(a.home.join(".bhai/daemon.json")).unwrap()).unwrap();
    assert_eq!(running["linked"], relay.as_str(), "{running}");
    let (rc, rest, before) = until_line(
        a.command(
            &backend,
            &[
                "-C",
                &a.home.join("work/proj").display().to_string(),
                "--rc",
                &relay,
                "--headless",
            ],
        ),
        "bhai: debug server on ",
    )
    .await;
    let _ = rest;
    let rc_id = before
        .iter()
        .find_map(|line| line.strip_prefix("bhai: session "))
        .unwrap()
        .trim()
        .to_string();
    let listed = phone_a
        .until("the --rc session by the daemon", |l| {
            l["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["id"] == rc_id.as_str() && s["via"] == "daemon")
        })
        .await;
    assert_eq!(
        Phone::ids(&listed).iter().filter(|s| **s == rc_id).count(),
        1,
        "listed once: {listed}"
    );
    let (status, state) = phone_a.get(&format!("/api/sessions/{rc_id}/state")).await;
    assert_eq!(status, StatusCode::OK, "{state}");
    assert_eq!(state["working"], false);
    // Through the relay, nothing widens what runs without asking.
    for (route, body) in [
        ("mode", json!({"mode": "bypass"})),
        ("trust", json!({})),
        ("allow", json!({"rule": "Bash(rm:*)"})),
        ("prompt", json!({"text": "/trust"})),
    ] {
        let id = uuid::Uuid::new_v4().to_string();
        let (status, why) = phone_a
            .post(&format!("/api/sessions/{rc_id}/{route}"), Some(&id), body)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{route}: {why}");
    }
    drop(rc);

    // Stop both, and they are gone.
    for (phone, session, machine) in [(&phone_a, &id, &a), (&phone_b, &other, &b)] {
        let (status, stopped) = phone
            .post(&format!("/api/sessions/{session}/stop"), None, json!({}))
            .await;
        assert_eq!(status, StatusCode::OK, "{stopped}");
        assert_eq!(stopped, json!({"stopped": true}));
        phone
            .until("stopped and gone", |l| !Phone::ids(l).contains(session))
            .await;
        let active = machine.home.join(".config/bhai/active");
        for file in [format!("{session}.json"), format!("{session}.lock")] {
            assert!(!active.join(&file).exists(), "{file} left behind");
        }
    }
    let (status, _) = phone_a.get(&format!("/api/sessions/{id}/state")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The stopped session is saved in its folder, and a phone resumes it from there.
    let (status, saved) = phone_a.get("/api/saved?folder=~%2Fwork%2Fproj").await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let first = &saved["sessions"][0];
    assert_eq!(first["id"], id.as_str(), "{saved}");
    assert!(first["items"].as_u64().unwrap() >= 2, "{saved}");
    let (status, _) = phone_a.get("/api/saved?folder=%2Ftmp").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = phone_a.get("/api/saved").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, refused) = phone_a
        .post(
            "/api/sessions",
            Some(&uuid::Uuid::new_v4().to_string()),
            json!({"folder": "~/work/proj", "resume": id, "mode": "bypass"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let (status, resumed) = phone_a
        .post(
            "/api/sessions",
            Some(&uuid::Uuid::new_v4().to_string()),
            json!({"folder": "~/work/proj", "resume": id, "mode": "auto"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["id"], id.as_str(), "{resumed}");
    let (status, snapshot) = phone_a.get(&format!("/api/sessions/{id}/snapshot")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        snapshot.to_string().contains("hello from the fake"),
        "{snapshot}"
    );
    let (status, _) = phone_a
        .post(&format!("/api/sessions/{id}/stop"), None, json!({}))
        .await;
    assert_eq!(status, StatusCode::OK);
    drop(scratch);
}

/// `bhai pair` on the machine, with its stdin to answer and its stdout read line by line.
struct Pairing {
    child: Child,
    stdin: tokio::process::ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
}

impl Pairing {
    fn start(machine: &Machine, backend: &str) -> Self {
        let mut command = machine.command(backend, &["pair"]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        tokio::spawn(async move { while let Ok(Some(_)) = stderr.next_line().await {} });
        Self {
            child,
            stdin,
            lines,
        }
    }

    /// The rest of the next stdout line starting with `prefix`.
    async fn line(&mut self, prefix: &str) -> String {
        let found = timeout(WAIT, async {
            while let Some(line) = self.lines.next_line().await.unwrap() {
                if let Some(rest) = line.strip_prefix(prefix) {
                    return Some(rest.to_string());
                }
            }
            None
        })
        .await;
        found
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("no `{prefix}` line from bhai pair"))
    }

    async fn answer(&mut self, text: &str) {
        use tokio::io::AsyncWriteExt as _;
        self.stdin
            .write_all(format!("{text}\n").as_bytes())
            .await
            .unwrap();
    }
}

/// What a phone learns from the pair link: the relay, the machine's id and key.
struct Link {
    relay: String,
    machine: String,
    key: Vec<u8>,
}

fn parse_link(link: &str) -> Link {
    use base64::Engine as _;
    let query = link.strip_prefix("bhai://pair?").unwrap();
    let get = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .unwrap()
    };
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(get("key"))
        .unwrap();
    assert_eq!(bhai::e2e::machine_id(&key), get("machine"));
    Link {
        relay: get("relay"),
        machine: get("machine"),
        key,
    }
}

/// A phone with its own key asks `link`'s machine to pair: the offer and the code it
/// shows.
async fn ask_to_pair(
    http: &reqwest::Client,
    link: &Link,
    device: &bhai::e2e::SigningKey,
    name: &str,
) -> (StatusCode, Value, Option<String>) {
    let nonce = bhai::e2e::random::<32>();
    let request =
        bhai::e2e::phone::pair_request(device, &link.relay, &link.machine, name, &nonce).unwrap();
    let response = http
        .post(format!("{}/api/pair/{}", link.relay, link.machine))
        .json(&request)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let offer: Value = response.json().await.unwrap_or(Value::Null);
    let code = (status == StatusCode::OK).then(|| {
        bhai::e2e::phone::pair_code_of(&offer, device, &link.relay, &link.key, &nonce).unwrap()
    });
    (status, offer, code)
}

/// Poll the pairing until the machine answers it.
async fn pairing_answer(http: &reqwest::Client, link: &Link, pairing: &str) -> (StatusCode, Value) {
    timeout(WAIT, async {
        loop {
            let response = http
                .get(format!(
                    "{}/api/pair/{}/{pairing}",
                    link.relay, link.machine
                ))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body: Value = response.json().await.unwrap_or(Value::Null);
            if status != StatusCode::ACCEPTED {
                return (status, body);
            }
        }
    })
    .await
    .expect("the machine never answered the pairing")
}

/// A paired phone's end-to-end channel through the relay.
struct Device {
    http: reqwest::Client,
    relay: String,
    token: String,
    channel: bhai::e2e::PhoneChannel,
}

impl Device {
    async fn connect(
        http: &reqwest::Client,
        relay: &str,
        key: &bhai::e2e::SigningKey,
        certificate: &bhai::e2e::Certificate,
    ) -> Self {
        let token = bhai::relay::login_device(http, relay, key, certificate)
            .await
            .unwrap();
        let ephemeral = bhai::e2e::Ephemeral::generate().unwrap();
        let (hello, message) =
            bhai::e2e::PhoneChannel::hello(key, certificate, relay, &ephemeral, bhai::e2e::now())
                .unwrap();
        let response = http
            .post(format!("{relay}/api/e2e"))
            .bearer_auth(&token)
            .json(&hello)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let accept: Value = response.json().await.unwrap();
        let channel =
            bhai::e2e::PhoneChannel::accept(&accept, &message, &ephemeral, certificate, relay)
                .unwrap();
        Self {
            http: http.clone(),
            relay: relay.to_string(),
            token,
            channel,
        }
    }

    /// POST an envelope to /api/e2e as it is.
    async fn raw(&self, envelope: &Value) -> (StatusCode, Value) {
        let response = self
            .http
            .post(format!("{}/api/e2e", self.relay))
            .bearer_auth(&self.token)
            .json(envelope)
            .send()
            .await
            .unwrap();
        (
            response.status(),
            response.json().await.unwrap_or(Value::Null),
        )
    }

    /// Ask the machine `request` end to end: the reply's status and JSON body, and the
    /// envelope that carried it, for replaying.
    async fn ask(&mut self, request: &bhai::e2e::Request) -> (u16, Value, Value) {
        let (counter, envelope) = self.channel.seal(request).unwrap();
        let (status, answer) = self.raw(&envelope).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let reply = self.channel.open(counter, &answer).unwrap();
        assert_eq!(reply.id, request.id);
        (reply.status, reply.json(), envelope)
    }

    async fn call(&mut self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = match body {
            Value::Null => Vec::new(),
            body => body.to_string().into_bytes(),
        };
        let (status, reply, _) = self
            .ask(&bhai::e2e::Request::new(method, path, &body))
            .await;
        (status, reply)
    }

    /// Wait until `check` holds of what `path` answers.
    async fn until(&mut self, what: &str, path: &str, check: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        let done = timeout(WAIT, async {
            loop {
                let (status, reply) = self.call("GET", path, Value::Null).await;
                if status == 200 && check(&reply) {
                    return reply;
                }
                last = reply;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        done.unwrap_or_else(|_| panic!("{what}: {last}"))
    }
}

#[tokio::test]
async fn a_paired_phone_drives_sessions_end_to_end_and_the_relay_reads_none_of_it() {
    const PROMPT: &str = "a prompt the relay must never read 7f3a";
    const ANSWER: &str = "an answer the relay must never read 9c1e";
    let scratch = Scratch::new();
    let fake = Arc::new(Fake::default());
    let backend = serve_fake(Arc::clone(&fake)).await;
    // The relay runs here, showing the test every route and body it carries.
    let carried: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let tapped = Arc::clone(&carried);
    let tap: bhai::relay::Tap =
        Arc::new(move |bytes: &[u8]| tapped.lock().unwrap().push(bytes.to_vec()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(bhai::relay::serve_on(listener, Some(tap)));
    let a = Machine::new(&scratch.0.join("a"), &relay);
    let key = a.key();
    let (_daemon, _, _) =
        until_line(a.command(&backend, &["daemon", "run"]), "bhai: daemon on ").await;
    let http = reqwest::Client::new();
    let link = Link {
        relay: relay.clone(),
        machine: key.id(),
        key: key.public(),
    };

    // With no `bhai pair` running, pairing is closed.
    let device = bhai::e2e::SigningKey::generate().unwrap();
    let closed = timeout(WAIT, async {
        loop {
            let (status, body, _) = ask_to_pair(&http, &link, &device, "early").await;
            if status != StatusCode::SERVICE_UNAVAILABLE {
                return (status, body);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(closed.0, StatusCode::CONFLICT, "{}", closed.1);
    assert_eq!(closed.1["code"], "pairing_closed");

    let mut pair = Pairing::start(&a, &backend);
    let scanned = parse_link(&format!("bhai://pair?{}", pair.line("bhai://pair?").await));
    assert_eq!(scanned.relay, relay);
    assert_eq!(scanned.machine, key.id());
    assert_eq!(scanned.key, key.public());

    // The first phone is refused on the machine.
    let (status, offer, code) = ask_to_pair(&http, &scanned, &device, "not mine").await;
    assert_eq!(status, StatusCode::OK, "{offer}");
    assert_eq!(pair.line("code: ").await, code.unwrap());
    pair.answer("n").await;
    let pairing = offer["pairing"].as_str().unwrap();
    let (status, answer) = pairing_answer(&http, &scanned, pairing).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["status"], "refused");

    // The second shows the same code as the machine and is approved.
    let phone = bhai::e2e::SigningKey::generate().unwrap();
    let (status, offer, code) = ask_to_pair(&http, &scanned, &phone, "Pixel 9").await;
    assert_eq!(status, StatusCode::OK, "{offer}");
    let shown = pair.line("code: ").await;
    assert_eq!(shown, code.unwrap());
    pair.answer("y").await;
    let pairing = offer["pairing"].as_str().unwrap();
    let (status, answer) = pairing_answer(&http, &scanned, pairing).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let certificate: bhai::e2e::Certificate =
        serde_json::from_value(answer["certificate"].clone()).unwrap();
    assert_eq!(certificate.verify(), Some(phone.public()));
    assert_eq!(certificate.machine, key.id());
    let paired = pair.line("paired ").await;
    assert!(paired.contains(&certificate.device), "{paired}");
    let exit = timeout(WAIT, pair.child.wait()).await.unwrap().unwrap();
    assert!(exit.success());
    use std::os::unix::fs::PermissionsExt as _;
    let devices = a.home.join(".bhai/devices.json");
    assert_eq!(
        std::fs::metadata(&devices).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let list = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_bhai"))
            .args(args)
            .env("HOME", &a.home)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let listed = list(&["devices"]);
    assert!(
        listed.contains(&certificate.device) && listed.contains("Pixel 9"),
        "{listed}"
    );
    assert!(!listed.contains("not mine"), "{listed}");

    // End to end: list, start with a prompt, read the answer, the index and an item.
    let mut device = Device::connect(&http, &relay, &phone, &certificate).await;
    let (status, sessions) = device.call("GET", "/sessions", Value::Null).await;
    assert_eq!((status, sessions), (200, json!({"sessions": []})));
    fake.replies.lock().unwrap().push_back(says(ANSWER));
    let start = bhai::e2e::Request::new(
        "POST",
        "/sessions/new",
        json!({"folder": "~/work/proj", "prompt": PROMPT})
            .to_string()
            .as_bytes(),
    );
    let (status, started, sent) = device.ask(&start).await;
    assert_eq!(status, 200, "{started}");
    let id = started["id"].as_str().unwrap().to_string();
    // The same request id again is the same start, not a second session.
    let (status, again, _) = device.ask(&start).await;
    assert_eq!((status, &again["id"]), (200, &started["id"]));
    // The same frame again is a replay.
    let (status, why) = device.raw(&sent).await;
    assert_eq!(
        (status, why["code"].as_str()),
        (StatusCode::CONFLICT, Some("replay"))
    );
    device
        .until("listed", "/sessions", |l| l.to_string().contains(&id))
        .await;
    let index = device
        .until(
            "answered",
            &format!("/sessions/{id}/transcript/index"),
            |index| {
                index["turns"]
                    .as_array()
                    .and_then(|turns| turns.last())
                    .is_some_and(|last| last["final"] == ANSWER)
            },
        )
        .await;
    let last = index["turns"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["prompt"], PROMPT);
    let n = last["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "message")
        .unwrap()["n"]
        .clone();
    let (status, item) = device
        .call(
            "GET",
            &format!("/sessions/{id}/transcript/item?n={n}"),
            Value::Null,
        )
        .await;
    assert_eq!((status, &item["text"]), (200, &json!(ANSWER)), "{item}");
    let (status, snapshot) = device
        .call("GET", &format!("/sessions/{id}/snapshot"), Value::Null)
        .await;
    assert_eq!(status, 200);
    assert!(snapshot.to_string().contains(PROMPT));
    // Followed live by long-poll: the events after the snapshot's seq, then a wait that
    // ends empty, then a cursor from the future to resync.
    let (status, polled) = device
        .call(
            "GET",
            &format!("/sessions/{id}/events/poll?since=0&wait=0"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 200, "{polled}");
    assert!(polled["events"].to_string().contains(ANSWER), "{polled}");
    let cursor = polled["cursor"].as_u64().unwrap();
    let seq = snapshot["state"]["seq"].as_u64().unwrap();
    let (status, quiet) = device
        .call(
            "GET",
            &format!("/sessions/{id}/events/poll?since={seq}&wait=1"),
            Value::Null,
        )
        .await;
    assert_eq!((status, &quiet["events"]), (200, &json!([])), "{quiet}");
    let (status, lost) = device
        .call(
            "GET",
            &format!("/sessions/{id}/events/poll?since={}", cursor + 1000),
            Value::Null,
        )
        .await;
    assert_eq!((status, &lost["code"]), (409, &json!("resync")), "{lost}");
    // The session's card, as a phone's list shows it.
    let (status, card) = device
        .call("GET", &format!("/sessions/{id}/card"), Value::Null)
        .await;
    assert_eq!(status, 200, "{card}");
    assert_eq!(
        (&card["status"], &card["seq"]),
        (&json!("idle"), &json!(seq)),
        "{card}"
    );
    // The daemon's merged list carries it with its own fields, and follows changes from
    // a cursor of its run.
    let cards = device
        .until("carded", "/cards", |c| {
            c["cards"].as_array().is_some_and(|cards| {
                cards
                    .iter()
                    .any(|c| c["id"] == id.as_str() && c["status"] == "idle")
            })
        })
        .await;
    let listed = &cards["cards"][0];
    assert_eq!(listed["attached"], false, "{cards}");
    assert!(listed["activity"].as_u64().is_some(), "{cards}");
    let run = cards["run"].as_str().unwrap().to_string();
    let cursor = cards["cursor"].as_u64().unwrap();
    let (status, other) = device
        .call(
            "GET",
            &format!("/events?since={cursor}&run=other"),
            Value::Null,
        )
        .await;
    assert_eq!((status, &other["code"]), (409, &json!("resync")), "{other}");

    // The remote limits hold end to end as on the plain path.
    for (route, body) in [
        ("mode", json!({"mode": "bypass"})),
        ("trust", json!({})),
        ("allow", json!({"rule": "Bash(rm:*)"})),
        ("prompt", json!({"text": "/trust"})),
    ] {
        let (status, why) = device
            .call("POST", &format!("/sessions/{id}/{route}"), body)
            .await;
        assert_eq!(status, 403, "{route}: {why}");
    }
    let outside = scratch.0.join("a/outside").display().to_string();
    let (status, _) = device
        .call("POST", "/sessions/new", json!({"folder": outside}))
        .await;
    assert_eq!(status, 403);
    let (status, _) = device.call("GET", "/pair/waiting", Value::Null).await;
    assert_eq!(status, 400, "the daemon's local routes stay local");

    // Stop it, and it is gone.
    let (status, stopped) = device
        .call("POST", &format!("/sessions/{id}/stop"), json!({}))
        .await;
    assert_eq!((status, stopped), (200, json!({"stopped": true})));
    device
        .until("gone", "/sessions", |l| !l.to_string().contains(&id))
        .await;
    // Its removal reaches a follower, after whatever else changed since the cursor.
    let mut since = cursor;
    loop {
        let (status, changes) = device
            .call(
                "GET",
                &format!("/events?since={since}&run={run}&wait=20"),
                Value::Null,
            )
            .await;
        assert_eq!(status, 200, "{changes}");
        let events = changes["events"].as_array().unwrap();
        assert!(!events.is_empty(), "no removal within the wait");
        if events
            .iter()
            .any(|e| e["type"] == "removed" && e["id"] == id.as_str())
        {
            break;
        }
        since = changes["cursor"].as_u64().unwrap();
    }

    // With the legacy path off, a phone holding the machine key is refused on the
    // machine, while the paired device carries on.
    let config = a.home.join(".config/bhai/config.toml");
    let before = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{before}legacy_controller = false\n")).unwrap();
    let legacy = Phone::new(&relay, &key).await;
    let (status, why) = legacy.get("/api/folders").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{why}");
    assert!(
        why["error"].as_str().unwrap().contains("bhai pair"),
        "{why}"
    );
    let (status, _) = device.call("GET", "/folders", Value::Null).await;
    assert_eq!(status, 200);
    std::fs::write(&config, before).unwrap();

    // A device grant is no controller.
    let status = http
        .get(format!("{relay}/api/sessions"))
        .bearer_auth(&device.token)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Revoked on the machine, it is refused on its open channel and at a new hello.
    list(&["devices", "revoke", "Pixel 9"]);
    assert!(list(&["devices"]).contains("revoked"));
    let (_, envelope) = device
        .channel
        .seal(&bhai::e2e::Request::new("GET", "/sessions", b""))
        .unwrap();
    let (status, why) = device.raw(&envelope).await;
    assert_eq!(
        (status, why["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("revoked"))
    );
    let ephemeral = bhai::e2e::Ephemeral::generate().unwrap();
    let (hello, _) =
        bhai::e2e::PhoneChannel::hello(&phone, &certificate, &relay, &ephemeral, bhai::e2e::now())
            .unwrap();
    let (status, why) = device.raw(&hello).await;
    assert_eq!(
        (status, why["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("revoked"))
    );

    // The relay carried all of that and read none of it: not the prompt, not the
    // answer, not the project, not even which routes were asked.
    let seen = |carried: &[Vec<u8>], needle: &str| {
        carried
            .iter()
            .any(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
    };
    let end_to_end = carried.lock().unwrap().clone();
    assert!(
        seen(&end_to_end, "\"type\":\"frame\""),
        "the tap saw no frames"
    );
    for secret in [PROMPT, ANSWER, "work/proj", "transcript", "/sessions/"] {
        assert!(!seen(&end_to_end, secret), "the relay read {secret:?}");
    }
    // A legacy controller's request, by contrast, it reads: the tap is not blind.
    let (status, _) = legacy.get("/api/folders").await;
    assert_eq!(status, StatusCode::OK);
    assert!(seen(&carried.lock().unwrap(), "work/proj"));
    drop(scratch);
}

/// A device the machine lists, made here rather than by `bhai pair`: freezing the
/// machine puts an idle session in `ask`, and stops a busy one (goal paused, queue
/// cleared, approval rejected, turn interrupted), and the audit log names the device
/// behind each remote change and none of the reads.
#[tokio::test]
async fn a_paired_device_freezes_the_machine_and_reads_whom_the_audit_names() {
    let scratch = Scratch::new();
    let fake = Arc::new(Fake::default());
    let backend = serve_fake(Arc::clone(&fake)).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(bhai::relay::serve_on(listener, None));
    let a = Machine::new(&scratch.0.join("a"), &relay);
    let machine = a.key().signing_key().unwrap();
    let phone = bhai::e2e::SigningKey::generate().unwrap();
    let certificate =
        bhai::e2e::Certificate::issue(&machine, &phone.public(), "Pixel 9", bhai::e2e::now())
            .unwrap();
    bhai::e2e::save_devices(
        &a.home,
        &[bhai::e2e::Device {
            id: certificate.device.clone(),
            name: "Pixel 9".into(),
            key: certificate.key.clone(),
            created: certificate.created,
            revoked: None,
        }],
    )
    .unwrap();
    let (_daemon, _, _) =
        until_line(a.command(&backend, &["daemon", "run"]), "bhai: daemon on ").await;
    let http = reqwest::Client::new();
    // Until the daemon links, the relay has no machine to hand a hello to.
    timeout(WAIT, async {
        loop {
            if let Ok(token) = bhai::relay::login_device(&http, &relay, &phone, &certificate).await
            {
                let ephemeral = bhai::e2e::Ephemeral::generate().unwrap();
                let (hello, _) = bhai::e2e::PhoneChannel::hello(
                    &phone,
                    &certificate,
                    &relay,
                    &ephemeral,
                    bhai::e2e::now(),
                )
                .unwrap();
                let response = http
                    .post(format!("{relay}/api/e2e"))
                    .bearer_auth(&token)
                    .json(&hello)
                    .send()
                    .await
                    .unwrap();
                if response.status() == StatusCode::OK {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the daemon never linked");
    let mut device = Device::connect(&http, &relay, &phone, &certificate).await;

    let (status, started) = device
        .call(
            "POST",
            "/sessions/new",
            json!({"folder": "~/work/proj", "mode": "auto"}),
        )
        .await;
    assert_eq!(status, 200, "{started}");
    let id = started["id"].as_str().unwrap().to_string();
    device
        .until("listed", "/sessions", |l| l.to_string().contains(&id))
        .await;

    let (status, frozen) = device.call("POST", "/freeze", json!({})).await;
    assert_eq!(status, 200, "{frozen}");
    let steps = &frozen["frozen"][0];
    assert_eq!(steps["id"], id.as_str(), "{frozen}");
    assert_eq!(
        (&steps["steps"]["mode"], &steps["steps"]["queue/clear"]),
        (&json!(200), &json!(200)),
        "{frozen}"
    );
    let (status, state) = device
        .call("GET", &format!("/sessions/{id}/state"), Value::Null)
        .await;
    assert_eq!((status, &state["mode"]), (200, &json!("ask")), "{state}");

    // A busy session: a goal working, a command waiting on an answer, a prompt queued
    // behind it, and the model's next call never answered, so the turn is still running
    // when the freeze reaches it.
    {
        let mut replies = fake.replies.lock().unwrap();
        // A goal plans before it changes anything.
        let plan = json!({"plan": [{"step": "make the marker", "status": "in_progress"}]});
        replies.push_back(calls("update_plan", plan));
        replies.push_back(calls("bash", json!({"command": "touch frozen-marker"})));
        replies.push_back(HANG.to_string());
    }
    let (status, set) = device
        .call(
            "POST",
            &format!("/sessions/{id}/goal"),
            json!({"text": "make the marker file"}),
        )
        .await;
    assert_eq!(status, 200, "{set}");
    let state = device
        .until("asking", &format!("/sessions/{id}/state"), |s| {
            s["pending"]["command"]
                .as_str()
                .is_some_and(|c| c.contains("frozen-marker"))
        })
        .await;
    assert_eq!(
        (&state["working"], &state["goal"]["state"]),
        (&json!(true), &json!("active")),
        "{state}"
    );
    let (status, queued) = device
        .call(
            "POST",
            &format!("/sessions/{id}/prompt"),
            json!({"text": "after the marker"}),
        )
        .await;
    assert_eq!(status, 200, "{queued}");
    let (status, frozen) = device.call("POST", "/freeze", json!({})).await;
    assert_eq!(status, 200, "{frozen}");
    assert_eq!(
        frozen["frozen"][0]["steps"],
        json!({"mode": 200, "goal": 200, "queue/clear": 200, "reject": 200, "interrupt": 200}),
        "{frozen}"
    );
    let state = device
        .until("frozen", &format!("/sessions/{id}/state"), |s| {
            s["working"] == false
        })
        .await;
    assert_eq!(state["mode"], "ask", "{state}");
    assert_eq!(state["goal"]["state"], "paused", "{state}");
    assert!(state["pending"].is_null(), "{state}");
    assert_eq!(state["queued"], json!([]), "{state}");
    assert!(!a.home.join("work/proj/frozen-marker").exists());

    let (status, audit) = device.call("GET", "/audit?limit=10", Value::Null).await;
    assert_eq!(status, 200, "{audit}");
    let entries = audit["entries"].as_array().unwrap();
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "/freeze",
            &format!("/sessions/{id}/prompt"),
            &format!("/sessions/{id}/goal"),
            "/freeze",
            "/sessions/new"
        ],
        "{audit}"
    );
    for entry in entries {
        assert_eq!(entry["device"], certificate.device.as_str(), "{entry}");
        assert_eq!(entry["name"], "Pixel 9", "{entry}");
        assert_eq!(entry["status"], 200, "{entry}");
    }
    assert!(audit["next"].is_null());
    use std::os::unix::fs::PermissionsExt as _;
    let log = a.home.join(".bhai/audit.jsonl");
    assert_eq!(
        std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let (status, _) = device
        .call("POST", &format!("/sessions/{id}/stop"), json!({}))
        .await;
    assert_eq!(status, 200);
    drop(scratch);
}
