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

async fn responses(State(fake): State<Arc<Fake>>) -> Response {
    match fake.replies.lock().unwrap().pop_front() {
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
