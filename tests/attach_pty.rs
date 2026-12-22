//! `bhai attach` driven through a pty whose other end never answers a terminal query,
//! as a script or a half-dead client is: whatever the attach does, the session it
//! reached keeps running, minimised.
//!
//! `BHAI_TEST_BASE_URL` only moves the backend in a debug build, so these only run there.
#![cfg(debug_assertions)]
#![allow(unsafe_code)]

#[path = "support/temp_root.rs"]
mod temp_root;

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A JWT whose `exp` is 2100-01-01, so auth never tries to refresh it.
const ACCESS_TOKEN: &str = "e30.eyJleHAiOjQxMDI0NDQ4MDB9.c2ln";

/// A home under the real /tmp, short enough for terminal sockets; every process started
/// in it is killed with it.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let tmp = Path::new("/tmp").canonicalize().unwrap();
        let dir = tmp.join(format!(
            "ba-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        let (home, codex) = (dir.join("home"), dir.join("codex"));
        for d in [&home.join("proj"), &home.join(".config/bhai"), &codex] {
            std::fs::create_dir_all(d).unwrap();
        }
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        let auth =
            serde_json::json!({ "tokens": { "access_token": ACCESS_TOKEN, "account_id": "acct" } });
        std::fs::write(codex.join("auth.json"), auth.to_string()).unwrap();
        std::fs::write(codex.join("config.toml"), "model = \"gpt-5.5\"\n").unwrap();
        std::fs::write(
            home.join(".config/bhai/config.toml"),
            "websocket = false\ntitle = false\n",
        )
        .unwrap();
        Self(dir)
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bhai"));
        command
            .args(args)
            .current_dir(self.home().join("proj"))
            .env("HOME", self.home())
            .env("CODEX_HOME", self.0.join("codex"))
            // Nothing listens there; an idle session makes no model call.
            .env("BHAI_TEST_BASE_URL", "http://127.0.0.1:9")
            .env("BHAI_NO_DAEMON", "1")
            .env("TERM", "xterm-256color")
            .env_remove("BHAI_MODEL")
            .env_remove("BHAI_MODE")
            .env_remove("BHAI_EFFORT")
            .env_remove("BHAI_BACKGROUND");
        command
    }

    /// The ids `bhai ls` lists as minimised.
    fn minimised(&self) -> Vec<String> {
        let out = self.command(&["ls"]).stdin(Stdio::null()).output().unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| line.contains("minimised"))
            .filter_map(|line| line.split_whitespace().next().map(str::to_string))
            .collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = Command::new("pkill")
            .args(["-KILL", "-f"])
            .arg(&self.0)
            .status();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A process on its own pty, whose output is drained and never answered.
struct OnPty {
    child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    master: OwnedFd,
}

impl OnPty {
    fn spawn(mut command: Command, cols: u16, rows: u16) -> Self {
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty initializes both descriptors and reads a valid winsize.
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        assert_eq!(opened, 0, "openpty");
        // SAFETY: openpty returned these as new descriptors this test owns.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        command
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe calls run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut reader = File::from(master.try_clone().unwrap());
        let sink = Arc::clone(&output);
        std::thread::spawn(move || {
            let mut bytes = [0u8; 8192];
            while let Ok(n) = reader.read(&mut bytes) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&bytes[..n]);
            }
        });
        Self {
            child,
            output,
            master,
        }
    }

    fn send(&self, bytes: &[u8]) {
        File::from(self.master.try_clone().unwrap())
            .write_all(bytes)
            .unwrap();
    }

    #[cfg(target_os = "macos")]
    fn cpu_time(&self) -> Duration {
        let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v0>::uninit();
        // SAFETY: RUSAGE_INFO_V0 writes this struct on success; the child is unreaped.
        let usage = unsafe {
            let result = libc::proc_pid_rusage(
                self.child.id() as i32,
                libc::RUSAGE_INFO_V0,
                usage.as_mut_ptr().cast(),
            );
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
            usage.assume_init()
        };
        Duration::from_nanos(usage.ri_user_time + usage.ri_system_time)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }

    fn wait_for(&self, needle: &str, within: Duration) {
        let deadline = Instant::now() + within;
        while !self.text().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "no `{needle}` in:\n{}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn signal(&self, signal: i32) {
        // SAFETY: the pid is this test's unreaped child.
        unsafe { libc::kill(self.child.id() as i32, signal) };
    }

    /// Its exit status, killing it if it has not exited `within`.
    fn exit(mut self, within: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        None
    }
}

#[test]
fn startup_edits_a_draft_without_waiting_for_terminal_replies_or_backend() {
    use std::io::{BufRead as _, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;

    let scratch = Scratch::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (request_seen, request) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    let backend = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("GET /api/tags "), "{line}");
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        }
        request_seen.send(()).unwrap();
        proceed.recv_timeout(Duration::from_secs(10)).unwrap();
        let body = r#"{"models":[{"name":"startup-test:latest"}]}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let mut command = scratch.command(&["--model", "ollama:startup-test", "--mode", "ask"]);
    command.env("BHAI_OLLAMA_URL", url);
    let start = Instant::now();
    let terminal = OnPty::spawn(command, 120, 40);
    terminal.wait_for("submits", Duration::from_secs(10));
    eprintln!("editable prompt observed after {:?}", start.elapsed());
    request.recv_timeout(Duration::from_secs(10)).unwrap();
    // Press Enter before the session is ready, then keep editing the same draft.
    terminal.send(b"\x1b[200~early-draft\x1b[201~\r!");
    terminal.wait_for("early-draft", Duration::from_secs(10));
    terminal.wait_for("!", Duration::from_secs(10));
    let boot = terminal.text();
    assert!(
        !boot.contains("for commands"),
        "ready before preflight: {boot}"
    );
    let release_at = Instant::now();
    release.send(()).unwrap();
    terminal.wait_for("for commands", Duration::from_secs(10));
    eprintln!(
        "ready prompt observed {:?} after preflight was released",
        release_at.elapsed()
    );
    let output = terminal.text();
    assert!(
        output[boot.len()..].contains("early-draft!"),
        "lost draft at handoff: {output}"
    );
    assert!(
        !terminal.text().contains("\x1b[?u"),
        "queried keyboard support"
    );
    terminal.signal(libc::SIGHUP);
    assert!(terminal.exit(Duration::from_secs(10)).unwrap().success());
    backend.join().unwrap();
}

#[test]
fn direct_tui_does_not_query_keyboard_support() {
    let scratch = Scratch::new();
    let mut command = scratch.command(&["__terminal-child"]);
    command.env_remove("BHAI_TERMINAL_SOCKET");
    let terminal = OnPty::spawn(command, 120, 40);
    terminal.wait_for("for commands", Duration::from_secs(10));
    let output = terminal.text();
    assert!(output.contains("\x1b[>1u"), "no keyboard push");
    assert!(!output.contains("\x1b[?u"), "queried keyboard support");
    terminal.signal(libc::SIGTERM);
    assert!(terminal.exit(Duration::from_secs(10)).is_some());
}

#[test]
fn exit_does_not_wait_for_the_worktree_registry() {
    let scratch = Scratch::new();
    let terminal = OnPty::spawn(scratch.command(&["--mode", "ask"]), 120, 40);
    terminal.wait_for("for commands", Duration::from_secs(10));

    let dir = scratch.home().join("proj/.bhai");
    std::fs::create_dir_all(&dir).unwrap();
    let lock = File::create(dir.join("worktrees.lock")).unwrap();
    lock.lock().unwrap();
    let registry = dir.join("worktrees.json");
    let rows = "[ ]\n";
    std::fs::write(&registry, rows).unwrap();

    terminal.send(b"\x1b[200~/exit\x1b[201~\r");
    let output = Arc::clone(&terminal.output);
    let status = terminal.exit(Duration::from_secs(5));
    let output = output.lock().unwrap();
    let output = String::from_utf8_lossy(&output);
    assert!(
        status.is_some_and(|status| status.success()),
        "{status:?}: {output}"
    );
    assert!(
        output.contains("registry is busy; cleanup deferred"),
        "{output}"
    );
    assert_eq!(std::fs::read_to_string(registry).unwrap(), rows);
    drop(lock);
}

#[test]
fn failed_attaches_leave_the_session_running_minimised() {
    let scratch = Scratch::new();
    // The first terminal never answers the background query either.
    let first = OnPty::spawn(scratch.command(&[]), 120, 40);
    first.wait_for("for commands", Duration::from_secs(30));
    // Disambiguated keys (shift+enter) are pushed without asking a terminal that may
    // not be there to answer.
    assert!(first.text().contains("\x1b[>1u"), "no keyboard push");
    first.signal(libc::SIGHUP);
    assert!(
        first.exit(Duration::from_secs(10)).is_some(),
        "SIGHUP did not detach"
    );
    let ids = scratch.minimised();
    assert_eq!(ids.len(), 1, "one minimised session: {ids:?}");
    let id = &ids[0];

    // Sized, drained, never answering the cursor query a repaint once made, then hung up
    // on after that query would have timed out.
    let quiet = OnPty::spawn(scratch.command(&["attach", id]), 100, 30);
    quiet.wait_for("for commands", Duration::from_secs(15));
    #[cfg(target_os = "macos")]
    let start_cpu = quiet.cpu_time();
    std::thread::sleep(Duration::from_secs(4));
    #[cfg(target_os = "macos")]
    let idle_cpu = quiet.cpu_time() - start_cpu;
    assert!(
        !quiet.text().contains("Error"),
        "the attach failed: {}",
        quiet.text()
    );
    #[cfg(target_os = "macos")]
    eprintln!("idle attach used {idle_cpu:?} CPU in 4 seconds");
    quiet.send(b"n"); // Leave the test project untrusted and dismiss the startup prompt.
    quiet.wait_for("F3 minimise", Duration::from_secs(5));
    quiet.send(b"pty-keyboard-check");
    quiet.wait_for("pty-keyboard-check", Duration::from_secs(5));
    quiet.signal(libc::SIGHUP);
    assert!(
        quiet.exit(Duration::from_secs(10)).is_some(),
        "SIGHUP did not detach"
    );
    assert_eq!(&scratch.minimised(), &ids, "after a hung-up attach");
    #[cfg(target_os = "macos")]
    assert!(idle_cpu < Duration::from_millis(100), "idle attach spun");

    // A terminal with no size is refused, and the refusal ends nothing.
    let sizeless = OnPty::spawn(scratch.command(&["attach", id]), 0, 0);
    sizeless.wait_for("invalid terminal size", Duration::from_secs(15));
    sizeless.exit(Duration::from_secs(10));
    assert_eq!(&scratch.minimised(), &ids, "after an sizeless attach");

    // A client killed outright.
    let killed = OnPty::spawn(scratch.command(&["attach", id]), 80, 24);
    killed.wait_for("for commands", Duration::from_secs(15));
    killed.signal(libc::SIGKILL);
    killed.exit(Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(&scratch.minimised(), &ids, "after a killed attach");

    // And it is still whole: a real attach reaches it again.
    let again = OnPty::spawn(scratch.command(&["attach", id]), 120, 40);
    again.wait_for("for commands", Duration::from_secs(15));
    again.signal(libc::SIGHUP);
    again.exit(Duration::from_secs(10));
    assert_eq!(&scratch.minimised(), &ids, "after a last attach");
}
