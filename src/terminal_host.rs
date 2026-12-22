//! Private PTY supervisor and detachable native terminal frontend.
#![allow(unsafe_code)]

use anyhow::{Context, Result, bail, ensure};
use ratatui::crossterm;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            process::ExitStatusExt as _,
        },
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, unix::AsyncFd},
    net::{UnixListener, UnixStream},
    process::Command,
    sync::mpsc,
};

pub const HOST_FLAG: &str = "__terminal-host";
pub const CHILD_FLAG: &str = "__terminal-child";
/// As [`HOST_FLAG`], for a host that starts its session with no terminal attached.
pub const DETACHED_FLAG: &str = "__terminal-host-detached";
pub const SOCKET_ENV: &str = crate::childenv::TERMINAL_SOCKET_ENV;
const ATTACH: u8 = 1;
const INPUT: u8 = 2;
const RESIZE: u8 = 3;
const MINIMISE: u8 = 4;
const STATUS: u8 = 5;
const OUTPUT: u8 = 6;
const OK: u8 = 7;
const ERROR: u8 = 8;
const EXIT: u8 = 9;
const DETACH: u8 = 10;
const WATCH: u8 = 11;
const LIFECYCLE: u8 = 12;
const BACKDROP: u8 = 13;
const GET_BACKDROP: u8 = 14;
const BACKDROP_WINDOW: Duration = Duration::from_secs(1);
const BUSY: &[u8] = b"terminal is already attached";
const MAX_FRAME: usize = 65536;
type Frame = (u8, Vec<u8>);

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub attached: bool,
}

pub(crate) const LIFECYCLE_LOG: &str = "terminal.jsonl";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DetachReason {
    Minimise,
    InputClosed,
    Hangup,
    Terminated,
    Interrupted,
    ConnectionClosed,
    OutputTimedOut,
    OutputFailed,
    PtyWriteFailed,
    InputOverflow,
    InvalidSize,
}

impl DetachReason {
    fn label(self) -> &'static str {
        match self {
            Self::Minimise => "minimised",
            Self::InputClosed => "terminal input closed",
            Self::Hangup => "frontend received SIGHUP",
            Self::Terminated => "frontend received SIGTERM",
            Self::Interrupted => "frontend received SIGINT",
            Self::ConnectionClosed => "frontend connection closed",
            Self::OutputTimedOut => "frontend stopped reading output (write timed out)",
            Self::OutputFailed => "writing to frontend failed",
            Self::PtyWriteFailed => "writing to the session PTY failed",
            Self::InputOverflow => "frontend input queue overflowed",
            Self::InvalidSize => "invalid terminal resize",
        }
    }

    fn frame(self, kind: u8) -> Frame {
        (
            kind,
            serde_json::to_vec(&self).expect("serializable reason"),
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct LifecycleEvent {
    at: chrono::DateTime<chrono::Utc>,
    // No reason means an attachment, not a detachment.
    reason: Option<DetachReason>,
}

#[derive(Default)]
struct Lifecycle {
    watcher: Option<(u64, mpsc::Sender<Frame>)>,
    // The first frontend can attach before the worker starts watching.
    startup: std::collections::VecDeque<Frame>,
    watched: bool,
}

impl Lifecycle {
    fn record(&mut self, reason: Option<DetachReason>) {
        let event = LifecycleEvent {
            at: chrono::Utc::now(),
            reason,
        };
        let frame = (
            LIFECYCLE,
            serde_json::to_vec(&event).expect("serializable lifecycle event"),
        );
        if let Some((_, tx)) = &self.watcher {
            let _ = tx.try_send(frame);
        } else if !self.watched {
            if self.startup.len() == 16 {
                self.startup.pop_front();
            }
            self.startup.push_back(frame);
        }
    }

    fn watch(&mut self, id: u64, reply: mpsc::Sender<Frame>, replay: bool) {
        for frame in self.startup.drain(..) {
            if replay {
                let _ = reply.try_send(frame);
            }
        }
        self.watched = true;
        self.watcher = Some((id, reply));
    }
}

fn private_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        meta.is_dir()
            && !meta.file_type().is_symlink()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o077 == 0,
        "terminal directory must be owned and private"
    );
    Ok(())
}

fn check_path(path: &Path, socket: bool) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    ensure!(
        path.is_absolute() && path.as_os_str().as_bytes().len() < 104,
        "terminal socket path must be absolute and shorter than 104 bytes"
    );
    private_dir(path.parent().context("socket has no parent")?)?;
    // Reject symlinks in every ancestor, including otherwise trusted registry paths. A
    // root-owned sticky directory such as /tmp is fine: no one else can move what is in it.
    for ancestor in path.parent().unwrap().ancestors() {
        let meta = fs::symlink_metadata(ancestor)
            .with_context(|| format!("terminal socket ancestor {}", ancestor.display()))?;
        // SAFETY: geteuid has no preconditions.
        let owner = meta.uid() == 0 || meta.uid() == unsafe { libc::geteuid() };
        let sticky = meta.uid() == 0 && meta.mode() & 0o1000 != 0;
        let why = if meta.file_type().is_symlink() {
            let real = fs::canonicalize(ancestor)
                .map_or_else(|_| "an unresolved path".into(), |p| p.display().to_string());
            Some(format!(
                "is a symlink to {real}; set HOME to a path with no symlinks in it"
            ))
        } else if !meta.is_dir() {
            Some("is not a directory".to_string())
        } else if !owner {
            Some("is owned by another user".to_string())
        } else if meta.mode() & 0o022 != 0 && !sticky {
            Some("is writable by group or others".to_string())
        } else {
            None
        };
        if let Some(why) = why {
            bail!(
                "untrusted terminal socket ancestor: {} {why}",
                ancestor.display()
            );
        }
    }
    if socket {
        let meta = fs::symlink_metadata(path)?;
        // SAFETY: geteuid has no preconditions.
        ensure!(
            meta.file_type().is_socket()
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o077 == 0,
            "terminal socket must be owned and private"
        );
    }
    Ok(())
}

/// Where a worker leaves the error it exits with. Anything it writes to the pty goes
/// with the alternate screen, so the frontend prints this once the terminal is restored.
fn failure_path(socket: &Path) -> PathBuf {
    socket.with_extension("err")
}

const MAX_FAILURE: u64 = 16384;

/// Record `message` for the host to deliver with the worker's exit status.
pub fn record_failure(socket: &Path, message: &str) {
    if let Ok(mut file) = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(failure_path(socket))
    {
        let _ = writeln!(file, "{message}");
    }
}

/// Record panics as failures too; hooks set later chain to this one.
pub fn record_panics(socket: PathBuf) {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        record_failure(&socket, &info.to_string());
        hook(info);
    }));
}

/// What a session started with no terminal recorded as it failed, once its host is gone.
pub fn take_failure_text(socket: &Path) -> String {
    String::from_utf8_lossy(&take_failure(socket))
        .trim()
        .to_string()
}

fn take_failure(socket: &Path) -> Vec<u8> {
    let path = failure_path(socket);
    let mut bytes = Vec::new();
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        let _ = file.take(MAX_FAILURE).read_to_end(&mut bytes);
    }
    let _ = fs::remove_file(&path);
    bytes
}

fn terminal_directory() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is unset")?;
    Ok(PathBuf::from(home).join(".config/bhai/terminals"))
}

fn trusted_path(path: &Path) -> Result<()> {
    let root = terminal_directory()?;
    ensure!(
        path.starts_with(&root)
            && !path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir)),
        "socket is outside the terminal directory"
    );
    private_dir(&root)?;
    Ok(())
}

fn create_terminal_directory() -> Result<PathBuf> {
    let directory = terminal_directory()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    private_dir(&directory)?;
    Ok(directory)
}

/// Show the startup view before starting the worker that will take over the screen.
pub async fn launch(args: Vec<String>) -> Result<Ended> {
    let frontend = Frontend::open(true)?;
    let directory = create_terminal_directory()?;
    let path = directory.join(format!(
        "{}.sock",
        &uuid::Uuid::new_v4().simple().to_string()[..16]
    ));
    check_path(&path, false)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(HOST_FLAG)
        .arg(&path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the closure only invokes async-signal-safe process setup functions.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut supervisor = command.spawn()?;
    for _ in 0..200 {
        if matches!(
            tokio::time::timeout(Duration::from_millis(250), status(&path)).await,
            Ok(Ok(_))
        ) {
            let stream = attach_stream(&path, size_bytes()?).await?;
            return run_frontend(frontend, stream).await;
        }
        if let Some(status) = supervisor.try_wait()? {
            bail!("terminal host exited: {status}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    bail!("terminal host did not become ready")
}

/// A session started by [`start_detached`]: its socket, and the host to reap.
pub struct Detached {
    pub socket: PathBuf,
    pub host: tokio::process::Child,
}

/// Start a session in `cwd` the way `/minimise` leaves one: running on a terminal host
/// that nothing is attached to, for `bhai attach` to reach later. Returns once the host
/// answers; the session registers itself in the peer registry after that.
pub async fn start_detached(
    args: Vec<String>,
    cwd: &Path,
    env: &[(String, String)],
) -> Result<Detached> {
    let directory = create_terminal_directory()?;
    let socket = directory.join(format!(
        "{}.sock",
        &uuid::Uuid::new_v4().simple().to_string()[..16]
    ));
    check_path(&socket, false)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(DETACHED_FLAG)
        .arg(&socket)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: the closure only invokes async-signal-safe process setup functions.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut host = command.spawn()?;
    for _ in 0..200 {
        if matches!(
            tokio::time::timeout(Duration::from_millis(250), status(&socket)).await,
            Ok(Ok(_))
        ) {
            return Ok(Detached { socket, host });
        }
        if let Some(status) = host.try_wait()? {
            bail!("terminal host exited: {status}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = host.start_kill();
    bail!("terminal host did not become ready")
}

/// Run the host; `attached` is false for one [`start_detached`] started.
pub async fn host(path: PathBuf, args: Vec<String>, attached: bool) -> Result<()> {
    trusted_path(&path)?;
    let mut command = Command::new(std::env::current_exe()?);
    command.arg(CHILD_FLAG).args(args);
    host_inner(path, command, attached).await
}

struct SocketGuard {
    path: PathBuf,
    device: u64,
    inode: u64,
}
impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.path)
            && meta.dev() == self.device
            && meta.ino() == self.inode
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct WorkerGuard(Option<u32>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: this is the unreaped child's dedicated process group.
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
        }
    }
}

fn pty() -> Result<(AsyncFd<OwnedFd>, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty initializes both descriptors and reads a valid winsize.
    ensure!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        } == 0,
        "openpty: {}",
        io::Error::last_os_error()
    );
    // SAFETY: openpty returned newly owned descriptors.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        // SAFETY: both descriptors are owned here.
        ensure!(
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } >= 0,
            "fcntl: {}",
            io::Error::last_os_error()
        );
    }
    // SAFETY: only the master is changed to nonblocking mode.
    ensure!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } >= 0,
        "fcntl: {}",
        io::Error::last_os_error()
    );
    // SAFETY: OwnedFd keeps the descriptor open and stable until deregistration.
    Ok((unsafe { AsyncFd::register(master) }?, slave))
}

fn resize(fd: &impl AsRawFd, bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() == 4, "invalid terminal size");
    let cols = u16::from_be_bytes([bytes[0], bytes[1]]);
    let rows = u16::from_be_bytes([bytes[2], bytes[3]]);
    ensure!(cols > 0 && rows > 0, "empty terminal size");
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: ioctl reads a valid winsize for this owned PTY descriptor.
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &size) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // Editors need a repaint even when a new terminal has the same dimensions.
    let mut foreground: libc::pid_t = 0;
    // SAFETY: the group comes from this owned PTY's foreground process group.
    unsafe {
        if libc::ioctl(fd.as_raw_fd(), libc::TIOCGPGRP, &mut foreground) == 0 && foreground > 0 {
            libc::killpg(foreground, libc::SIGWINCH);
        }
    }
    Ok(())
}

async fn fd_read(fd: &AsyncFd<OwnedFd>, bytes: &mut [u8]) -> io::Result<usize> {
    loop {
        let mut ready = fd.readable().await?;
        let result = ready.try_io(|fd| {
            // SAFETY: bytes is writable for its entire length and fd is owned.
            let n = unsafe { libc::read(fd.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        });
        if let Ok(result) = result {
            return result;
        }
    }
}

async fn fd_write(fd: &AsyncFd<OwnedFd>, bytes: &[u8]) -> io::Result<usize> {
    loop {
        let mut ready = fd.writable().await?;
        if let Ok(result) = ready.try_io(|fd| {
            // SAFETY: bytes is readable for its entire length and fd is owned.
            let n = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }) {
            let n = result?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            return Ok(n);
        }
    }
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<Frame> {
    let kind = reader.read_u8().await?;
    let len = reader.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok((kind, bytes))
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), frame: &Frame) -> io::Result<()> {
    writer.write_u8(frame.0).await?;
    writer.write_u32(frame.1.len() as u32).await?;
    writer.write_all(&frame.1).await
}

struct Request {
    id: u64,
    frame: Frame,
    reply: mpsc::Sender<Frame>,
}

async fn connection(stream: UnixStream, id: u64, requests: mpsc::Sender<Request>) {
    let (mut reader, mut writer) = stream.into_split();
    let (reply, mut replies) = mpsc::channel(32);
    let closed = requests.clone();
    let close_reply = reply.downgrade();
    let input = tokio::spawn(async move {
        let first = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut reader)).await;
        let Ok(Ok(frame)) = first else {
            return;
        };
        if requests
            .send(Request {
                id,
                frame,
                reply: reply.clone(),
            })
            .await
            .is_err()
        {
            return;
        }
        let weak = reply.downgrade();
        drop(reply);
        while let Ok(frame) = read_frame(&mut reader).await {
            let Some(reply) = weak.upgrade() else {
                return;
            };
            if requests.send(Request { id, frame, reply }).await.is_err() {
                return;
            }
        }
        if let Some(reply) = weak.upgrade() {
            let _ = requests
                .send(Request {
                    id,
                    frame: DetachReason::ConnectionClosed.frame(0),
                    reply,
                })
                .await;
        }
    });
    let mut reason = DetachReason::ConnectionClosed;
    while let Some(frame) = replies.recv().await {
        match tokio::time::timeout(Duration::from_secs(2), write_frame(&mut writer, &frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                reason = DetachReason::OutputFailed;
                break;
            }
            Err(_) => {
                reason = DetachReason::OutputTimedOut;
                break;
            }
        }
        if matches!(frame.0, ERROR | STATUS | MINIMISE | EXIT) {
            break;
        }
    }
    input.abort();
    if let Some(reply) = close_reply.upgrade() {
        let _ = closed
            .send(Request {
                id,
                frame: reason.frame(0),
                reply,
            })
            .await;
    }
}

#[cfg(test)]
async fn host_command(path: PathBuf, command: Command) -> Result<()> {
    host_inner(path, command, false).await
}

async fn host_inner(path: PathBuf, mut command: Command, wait_for_terminal: bool) -> Result<()> {
    check_path(&path, false)?;
    let listener = UnixListener::bind(&path)?;
    let meta = fs::symlink_metadata(&path)?;
    let _socket = SocketGuard {
        path: path.clone(),
        device: meta.dev(),
        inode: meta.ino(),
    };
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let _ = fs::remove_file(failure_path(&path));
    let (master, slave) = pty()?;
    command
        .env(SOCKET_ENV, &path)
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave))
        .kill_on_drop(true);
    // SAFETY: only async-signal-safe calls run between spawn and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            libc::signal(libc::SIGUSR1, libc::SIG_IGN);
            Ok(())
        });
    }
    let (requests, mut incoming) = mpsc::channel::<Request>(32);
    let mut attached: Option<(u64, mpsc::Sender<Frame>)> = None;
    let mut lifecycle = Lifecycle::default();
    let mut next_id = 0;
    let mut connections = tokio::task::JoinSet::new();
    // Startup errors must reach the first terminal, not disappear before it connects.
    let startup = tokio::time::sleep(Duration::from_secs(60));
    tokio::pin!(startup);
    while wait_for_terminal && attached.is_none() {
        tokio::select! {
            _ = &mut startup => bail!("no terminal attached to start the session"),
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                next_id += 1;
                connections.spawn(connection(stream, next_id, requests.clone()));
            }
            Some(request) = incoming.recv() => {
                match request.frame.0 {
                    STATUS => { let _ = request.reply.try_send((STATUS, serde_json::to_vec(&Status { attached: false })?)); }
                    ATTACH if resize(master.get_ref(), &request.frame.1).is_ok() => {
                        attached = Some((request.id, request.reply));
                    }
                    _ => { let _ = request.reply.try_send((ERROR, b"attach a terminal to start the session".to_vec())); }
                }
            }
        }
        while connections.try_join_next().is_some() {}
    }
    let mut worker = match command.spawn() {
        Ok(worker) => worker,
        Err(error) => {
            if let Some((_, tx)) = attached.take() {
                let _ = tx.try_send((
                    ERROR,
                    format!("could not start session worker: {error}").into_bytes(),
                ));
                drop(tx);
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    while connections.join_next().await.is_some() {}
                })
                .await;
            }
            return Err(error).context("could not start session worker");
        }
    };
    if let Some((_, tx)) = &attached {
        lifecycle.record(None);
        let _ = tx.try_send((OK, vec![]));
    }
    let mut guard = WorkerGuard(worker.id());
    drop(command);
    // A session no terminal ever saw keeps its failure for whoever started it.
    let mut seen = attached.is_some();
    let mut pending_input = Vec::new();
    // Output the frontend has no room for yet. The pty is not read while it waits, so a
    // slow terminal slows the worker; a stuck one is dropped by the write timeout.
    let mut pending_output: Option<Vec<u8>> = None;
    let mut bytes = [0; 8192];
    let mut pty_open = true;
    let mut backdrop: Option<u8> = None;
    let mut backdrop_waiter: Option<(u64, mpsc::Sender<Frame>)> = None;
    loop {
        let sender = attached.as_ref().map(|(_, tx)| tx.clone());
        let mut detached = DetachReason::ConnectionClosed;
        tokio::select! {
            result = worker.wait() => {
                let status = result?;
                guard.0 = None;
                if let Some((_, tx)) = &attached {
                    let _ = tokio::time::timeout(Duration::from_millis(500), async {
                        if let Some(pending) = pending_output.take()
                            && tx.send((OUTPUT, pending)).await.is_err() { return; }
                        loop {
                            match fd_read(&master, &mut bytes).await {
                                Ok(n) if n > 0 => { if tx.send((OUTPUT, bytes[..n].to_vec())).await.is_err() { break; } }
                                _ => break,
                            }
                        }
                    }).await;
                    let mut exit = status.code().unwrap_or_else(|| -status.signal().unwrap_or(1)).to_be_bytes().to_vec();
                    exit.extend(take_failure(&path));
                    let _ = tokio::time::timeout(Duration::from_secs(2), tx.send((EXIT, exit))).await;
                }
                if seen {
                    let _ = fs::remove_file(failure_path(&path));
                }
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                next_id += 1;
                connections.spawn(connection(stream, next_id, requests.clone()));
            }
            output = fd_read(&master, &mut bytes), if pty_open && pending_output.is_none() => {
                match output {
                    Ok(0) => pty_open = false,
                    Ok(n) => {
                        if let Some((_, tx)) = &attached {
                            match tx.try_send((OUTPUT, bytes[..n].to_vec())) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full((_, data))) => pending_output = Some(data),
                                Err(mpsc::error::TrySendError::Closed(_)) => {}
                            }
                        }
                    }
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => pty_open = false,
                    Err(error) => return Err(error.into()),
                }
            }
            permit = reserve(sender.as_ref()), if pending_output.is_some() => {
                match permit {
                    Ok(permit) => permit.send((OUTPUT, pending_output.take().unwrap_or_default())),
                    Err(_) => pending_output = None,
                }
            }
            written = fd_write(&master, &pending_input), if !pending_input.is_empty() => {
                match written {
                    Ok(n) => { pending_input.drain(..n); }
                    Err(_) => {
                        detached = DetachReason::PtyWriteFailed;
                        attached = None;
                    }
                }
            }
            Some(request) = incoming.recv() => {
                let Request { id, frame: (kind, data), reply } = request;
                let owns = attached.as_ref().is_some_and(|(current, _)| *current == id);
                match kind {
                    ATTACH if attached.is_none() => {
                        if resize(master.get_ref(), &data).is_err() { let _ = reply.try_send((ERROR, b"invalid terminal size".to_vec())); continue; }
                        let _ = reply.try_send((OK, vec![]));
                        attached = Some((id, reply));
                        lifecycle.record(None);
                        seen = true;
                        if let Some(pid) = worker.id() {
                            // SAFETY: worker is an unreaped child, not a registry PID.
                            unsafe { libc::kill(pid as i32, libc::SIGUSR1); }
                        }
                    }
                    ATTACH => { let _ = reply.try_send((ERROR, BUSY.to_vec())); }
                    STATUS => { let _ = reply.try_send((STATUS, serde_json::to_vec(&Status { attached: attached.is_some() })?)); }
                    WATCH if !owns => lifecycle.watch(id, reply, data == [1]),
                    BACKDROP if owns && backdrop.is_none() && matches!(data.as_slice(), [0] | [1]) => {
                        backdrop = data.first().copied();
                        if let Some((_, waiter)) = backdrop_waiter.take() {
                            let _ = waiter.try_send((BACKDROP, data));
                        }
                    }
                    GET_BACKDROP if !owns && data.is_empty() => {
                        if let Some(light) = backdrop {
                            let _ = reply.try_send((BACKDROP, vec![light]));
                        } else {
                            backdrop_waiter = Some((id, reply));
                        }
                    }
                    MINIMISE => {
                        detached = DetachReason::Minimise;
                        if let Some((_, tx)) = attached.take() { let _ = tx.try_send((MINIMISE, vec![])); }
                        let _ = reply.try_send((MINIMISE, vec![]));
                    }
                    INPUT if owns => {
                        if pending_input.len() + data.len() <= MAX_FRAME {
                            pending_input.extend_from_slice(&data);
                        } else {
                            detached = DetachReason::InputOverflow;
                            attached = None;
                        }
                    }
                    RESIZE if owns => {
                        if resize(master.get_ref(), &data).is_err() {
                            detached = DetachReason::InvalidSize;
                            attached = None;
                        }
                    }
                    DETACH | 0 if owns => {
                        detached = serde_json::from_slice(&data).unwrap_or(DetachReason::ConnectionClosed);
                        attached = None;
                    }
                    0 if lifecycle.watcher.as_ref().is_some_and(|(current, _)| *current == id) => {
                        lifecycle.watcher = None;
                    }
                    0 if backdrop_waiter.as_ref().is_some_and(|(current, _)| *current == id) => {
                        backdrop_waiter = None;
                    }
                    0 => {}
                    _ => { let _ = reply.try_send((ERROR, b"invalid terminal request".to_vec())); }
                }
            }
        }
        if attached.is_none() {
            if sender.is_some() {
                lifecycle.record(Some(detached));
            }
            pending_input.clear();
            pending_output = None;
        }
        while connections.try_join_next().is_some() {}
    }
    drop(attached);
    drop(lifecycle);
    drop(backdrop_waiter);
    drop(incoming);
    drop(requests);
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

async fn reserve(
    sender: Option<&mpsc::Sender<Frame>>,
) -> Result<mpsc::Permit<'_, Frame>, mpsc::error::SendError<()>> {
    match sender {
        Some(sender) => sender.reserve().await,
        None => Err(mpsc::error::SendError(())),
    }
}

async fn connect(path: &Path) -> Result<UnixStream> {
    trusted_path(path)?;
    check_path(path, true)?;
    Ok(UnixStream::connect(path).await?)
}

pub async fn status(path: &Path) -> Result<Status> {
    let mut stream = connect(path).await?;
    write_frame(&mut stream, &(STATUS, vec![])).await?;
    let (kind, bytes) = read_frame(&mut stream).await?;
    ensure!(kind == STATUS, "terminal host refused status");
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) fn record_lifecycle(socket: PathBuf, dir: PathBuf, session: &crate::session::Session) {
    let privacy = session.privacy.clone();
    let mut events = session.subscribe();
    tokio::spawn(async move {
        loop {
            let epoch = privacy.epoch();
            let changed = async {
                while privacy.epoch() == epoch {
                    if matches!(
                        events.recv().await,
                        Err(tokio::sync::broadcast::error::RecvError::Closed)
                    ) {
                        return false;
                    }
                }
                true
            };
            let recording = async {
                if !privacy.active() {
                    let _ = save_lifecycle(&socket, &dir, &privacy, epoch).await;
                }
            };
            tokio::pin!(changed);
            let changed = tokio::select! {
                biased;
                changed = &mut changed => changed,
                () = recording => changed.await,
            };
            if !changed {
                break;
            }
        }
    });
}

async fn save_lifecycle(
    socket: &Path,
    dir: &Path,
    privacy: &crate::privacy::Privacy,
    epoch: u64,
) -> Result<()> {
    let mut stream = connect(socket).await?;
    write_frame(&mut stream, &(WATCH, vec![u8::from(epoch == 0)])).await?;
    loop {
        let (kind, data) = read_frame(&mut stream).await?;
        ensure!(kind == LIFECYCLE, "invalid terminal lifecycle event");
        let event: LifecycleEvent = serde_json::from_slice(&data)?;
        privacy.public_at(epoch, || {
            crate::sessions::private_dir(dir)?;
            let mut line = serde_json::to_vec(&event)?;
            line.push(b'\n');
            crate::sessions::private_append(&dir.join(LIFECYCLE_LOG))?.write_all(&line)?;
            Ok(())
        })?;
    }
}

pub(crate) fn lifecycle_report(path: &Path) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<LifecycleEvent>(line).ok())
        .map(|event| {
            let at = event
                .at
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            match event.reason {
                None => format!("- {at}: attached\n"),
                Some(reason) => format!("- {at}: detached ({})\n", reason.label()),
            }
        })
        .collect()
}

/// Wait for the initial native frontend's background (`true` for light), or return
/// `None` if the frontend did not answer. Poll this concurrently with startup and
/// drawing, never as a prerequisite for either. The host caches an early answer.
pub async fn initial_backdrop(socket: &Path) -> Option<bool> {
    tokio::time::timeout(BACKDROP_WINDOW + Duration::from_millis(250), async {
        let mut stream = connect(socket).await.ok()?;
        write_frame(&mut stream, &(GET_BACKDROP, vec![]))
            .await
            .ok()?;
        match read_frame(&mut stream).await.ok()? {
            (BACKDROP, data) if data == [0] => Some(false),
            (BACKDROP, data) if data == [1] => Some(true),
            _ => None,
        }
    })
    .await
    .ok()
    .flatten()
}

pub async fn minimise() -> Result<()> {
    let path = std::env::var_os(SOCKET_ENV).context("this session has no terminal host")?;
    let mut stream = connect(Path::new(&path)).await?;
    write_frame(&mut stream, &(MINIMISE, vec![])).await?;
    ensure!(
        read_frame(&mut stream).await?.0 == MINIMISE,
        "terminal host refused minimise"
    );
    Ok(())
}

fn size_bytes() -> Result<Vec<u8>> {
    let (cols, rows) = crossterm::terminal::size()?;
    Ok([cols.to_be_bytes(), rows.to_be_bytes()].concat())
}

struct TerminalInput {
    incoming: mpsc::Receiver<io::Result<Vec<u8>>>,
    wake: std::os::unix::net::UnixStream,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TerminalInput {
    fn new() -> io::Result<Self> {
        let mut tty = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/dev/tty")?;
        let (wake, stop) = std::os::unix::net::UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        let tty_fd = tty.as_raw_fd();
        let stop_fd = stop.as_raw_fd();
        let max_fd = tty_fd.max(stop_fd);
        if max_fd as usize >= libc::FD_SETSIZE {
            return Err(io::Error::other("terminal descriptor out of select range"));
        }
        let (send, incoming) = mpsc::channel(32);
        // Darwin's /dev/tty reports POLLNVAL to poll but supports select.
        let thread = std::thread::Builder::new()
            .name("terminal-input".into())
            .spawn(move || {
                let stop_fd = stop.as_raw_fd();
                let mut bytes = [0u8; 8192];
                loop {
                    let mut readable = std::mem::MaybeUninit::<libc::fd_set>::uninit();
                    // SAFETY: FD_ZERO initializes the set. Both descriptors are live and
                    // in range. With no timeout this waits for input or the detach socket.
                    let (ready, readable) = unsafe {
                        libc::FD_ZERO(readable.as_mut_ptr());
                        libc::FD_SET(tty_fd, readable.as_mut_ptr());
                        libc::FD_SET(stop_fd, readable.as_mut_ptr());
                        let ready = libc::select(
                            max_fd + 1,
                            readable.as_mut_ptr(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                        );
                        (ready, readable.assume_init())
                    };
                    if ready < 0 {
                        let error = io::Error::last_os_error();
                        if error.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        let _ = send.try_send(Err(error));
                        break;
                    }
                    // SAFETY: stop_fd is in range and select returned a valid set.
                    if unsafe { libc::FD_ISSET(stop_fd, &readable) } {
                        break;
                    }
                    // With no timeout, tty is the only other possible readable fd.
                    let n = match tty.read(&mut bytes) {
                        Ok(n) => n,
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        Err(error) => {
                            let _ = send.try_send(Err(error));
                            break;
                        }
                    };
                    if send
                        .blocking_send(Ok(bytes[..n as usize].to_vec()))
                        .is_err()
                        || n == 0
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            incoming,
            wake,
            thread: Some(thread),
        })
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        self.incoming.close();
        let _ = self.wake.write_all(&[1]);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct TerminalGuard;
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // Pop all keyboard enhancements, then restore the shell's terminal surface.
        let _ = io::stdout().write_all(b"\x1b[<999u\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1015l\x1b[?1006l\x1b[?2004l\x1b[?1004l\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// How an attached terminal came back to the shell.
#[derive(Debug, PartialEq)]
pub enum Ended {
    /// The session is still running.
    Detached,
    /// The session ended cleanly.
    Exited,
}

async fn attach_stream(path: &Path, size: Vec<u8>) -> Result<UnixStream> {
    let mut retries = 5;
    loop {
        let mut stream = connect(path).await?;
        write_frame(&mut stream, &(ATTACH, size.clone())).await?;
        let (kind, message) = read_frame(&mut stream).await?;
        if kind == ERROR && message == BUSY && retries > 0 {
            retries -= 1;
            tokio::time::sleep(Duration::from_millis(40)).await;
            continue;
        }
        ensure!(kind == OK, "{}", String::from_utf8_lossy(&message));
        return Ok(stream);
    }
}

pub async fn attach(path: &Path) -> Result<Ended> {
    let stream = attach_stream(path, size_bytes()?).await?;
    run_frontend(Frontend::open(false)?, stream).await
}

struct Frontend {
    hangup: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
    guard: TerminalGuard,
    starting: bool,
}

impl Frontend {
    fn open(starting: bool) -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let hangup = signal(SignalKind::hangup())?;
        let terminate = signal(SignalKind::terminate())?;
        let interrupt = signal(SignalKind::interrupt())?;
        crossterm::terminal::enable_raw_mode()?;
        let frontend = Self {
            hangup,
            terminate,
            interrupt,
            guard: TerminalGuard,
            starting,
        };
        let mut out = io::stdout().lock();
        out.write_all(b"\x1b[?1049h\x1b[2J\x1b[H")?;
        if starting {
            out.write_all(b"bhai\r\nStarting session...")?;
        }
        out.flush()?;
        Ok(frontend)
    }
}

async fn run_frontend(frontend: Frontend, stream: UnixStream) -> Result<Ended> {
    let Frontend {
        mut hangup,
        mut terminate,
        mut interrupt,
        guard,
        mut starting,
    } = frontend;
    let mut input = TerminalInput::new()?;
    io::stdout().write_all(
        b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1015h\x1b[?1006h\x1b[?2004h\x1b[?1004h\x1b[=1u",
    )?;
    // The worker is already running. Only this reader sees the real terminal reply.
    let mut backdrop =
        (starting && crate::backdrop::light(false).is_none() && crate::backdrop::can_query())
            .then(crate::backdrop::Filter::default);
    if backdrop.is_some() {
        io::stdout().write_all(crate::backdrop::QUERY)?;
    }
    io::stdout().flush()?;
    let backdrop_end = tokio::time::Instant::now() + BACKDROP_WINDOW;
    let mut backdrop_deadline = backdrop_end;
    let mut resized =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel(32);
    let output = tokio::spawn(async move {
        loop {
            let frame = read_frame(&mut reader).await;
            let ended = frame.is_err();
            if tx.send(frame).await.is_err() || ended {
                break;
            }
        }
    });
    // Aborting this task drops the socket read half even on errors below.
    struct Abort(tokio::task::JoinHandle<()>);
    impl Drop for Abort {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _output = Abort(output);
    let mut exit = None;
    let reason = loop {
        tokio::select! {
            frame = rx.recv() => match frame.context("lost connection to the terminal host; check `bhai ls`")?
                .context("lost connection to the terminal host; check `bhai ls`")? {
                (OUTPUT, bytes) => {
                    let mut out = io::stdout().lock();
                    if std::mem::take(&mut starting) {
                        out.write_all(b"\x1b[2J\x1b[H")?;
                    }
                    out.write_all(&bytes)?;
                    out.flush()?;
                }
                (MINIMISE, _) => break None,
                (EXIT, bytes) => {
                    let (code, message) = bytes.split_at_checked(4).context("invalid worker exit status")?;
                    let code = i32::from_be_bytes(code.try_into()?);
                    exit = Some((code, String::from_utf8_lossy(message).trim_end().to_string()));
                    break None;
                }
                _ => bail!("invalid terminal host response"),
            },
            bytes = input.incoming.recv() => {
                let Some(bytes) = bytes else { break Some(DetachReason::InputClosed); };
                let bytes = bytes?;
                if bytes.is_empty() { break Some(DetachReason::InputClosed); }
                let (bytes, light) = match &mut backdrop {
                    Some(filter) => filter.push(bytes),
                    None => (bytes, None),
                };
                if !bytes.is_empty() {
                    write_frame(&mut writer, &(INPUT, bytes)).await?;
                }
                if let Some(light) = light {
                    backdrop = None;
                    write_frame(&mut writer, &(BACKDROP, vec![u8::from(light)])).await?;
                } else if let Some(filter) = &backdrop {
                    // Standalone Escape is a key, not a reply unless more bytes follow.
                    backdrop_deadline = if filter.has_ambiguous_suffix() {
                        backdrop_end.min(tokio::time::Instant::now() + Duration::from_millis(25))
                    } else {
                        backdrop_end
                    };
                }
            }
            _ = tokio::time::sleep_until(backdrop_deadline), if backdrop.is_some() => {
                let bytes = backdrop.as_mut().map(|filter| filter.flush()).unwrap_or_default();
                if !bytes.is_empty() {
                    write_frame(&mut writer, &(INPUT, bytes)).await?;
                }
                if tokio::time::Instant::now() >= backdrop_end {
                    backdrop = None;
                }
                backdrop_deadline = backdrop_end;
            }
            _ = resized.recv() => { write_frame(&mut writer, &(RESIZE, size_bytes()?)).await?; }
            _ = hangup.recv() => break Some(DetachReason::Hangup),
            _ = terminate.recv() => break Some(DetachReason::Terminated),
            _ = interrupt.recv() => break Some(DetachReason::Interrupted),
        }
    };
    if let Some(reason) = reason {
        let _ = write_frame(&mut writer, &reason.frame(DETACH)).await;
    }
    drop(input);
    drop(guard);
    match exit {
        None => Ok(Ended::Detached),
        Some((0, _)) => Ok(Ended::Exited),
        Some((code, message)) if code < 0 && message.is_empty() => {
            bail!("session worker terminated by signal {}", -i64::from(code))
        }
        Some((code, message)) if message.is_empty() => {
            bail!("session worker exited with status {code}")
        }
        Some((_, message)) => bail!("{message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let root = create_terminal_directory().unwrap();
            let path = root.join(format!(
                "bhai-term-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            ));
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }
        fn socket(&self) -> PathBuf {
            self.0.join("s")
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    async fn start(directory: &Directory, script: &str) -> tokio::task::JoinHandle<Result<()>> {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script).current_dir(&directory.0);
        let task = tokio::spawn(host_command(directory.socket(), command));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if status(&directory.socket()).await.is_ok() {
                    break;
                }
                assert!(!task.is_finished(), "host exited before readiness");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task
    }

    async fn frontend(path: &Path, cols: u16, rows: u16) -> UnixStream {
        let mut stream = connect(path).await.unwrap();
        write_frame(
            &mut stream,
            &(ATTACH, [cols.to_be_bytes(), rows.to_be_bytes()].concat()),
        )
        .await
        .unwrap();
        assert_eq!(read_frame(&mut stream).await.unwrap().0, OK);
        stream
    }

    async fn until(stream: &mut UnixStream, needle: &str) -> String {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut output = String::new();
            loop {
                let (kind, bytes) = read_frame(stream).await.unwrap();
                assert_eq!(kind, OUTPUT);
                output.push_str(&String::from_utf8_lossy(&bytes));
                if output.contains(needle) {
                    return output;
                }
            }
        })
        .await
        .unwrap()
    }

    async fn detached(path: &Path) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while status(path).await.unwrap().attached {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn lifecycle_is_saved_across_minimise_signal_and_disconnect() {
        let directory = Directory::new();
        let task = start(&directory, "read line").await;
        let path = directory.socket();
        let first = frontend(&path, 80, 24).await;
        let mut minimise = connect(&path).await.unwrap();
        write_frame(&mut minimise, &(MINIMISE, vec![]))
            .await
            .unwrap();
        assert_eq!(read_frame(&mut minimise).await.unwrap().0, MINIMISE);
        drop(first);

        let dir = directory.0.join("debug");
        let log = dir.join(LIFECYCLE_LOG);
        let privacy = std::sync::Arc::new(crate::privacy::Privacy::default());
        let recorder = {
            let (path, dir, privacy) = (path.clone(), dir.clone(), privacy.clone());
            tokio::spawn(async move { save_lifecycle(&path, &dir, &privacy, 0).await })
        };
        let mut second = frontend(&path, 80, 24).await;
        write_frame(&mut second, &DetachReason::Hangup.frame(DETACH))
            .await
            .unwrap();
        detached(&path).await;
        drop(frontend(&path, 80, 24).await);
        detached(&path).await;

        let report = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let report = lifecycle_report(&log);
                if report.lines().count() >= 6 {
                    break report;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            report
                .lines()
                .map(|line| line.split_once(": ").unwrap().1)
                .collect::<Vec<_>>(),
            [
                "attached",
                "detached (minimised)",
                "attached",
                "detached (frontend received SIGHUP)",
                "attached",
                "detached (frontend connection closed)"
            ],
        );

        // An event already in flight may arrive after admission to private mode.
        privacy.begin();
        fs::remove_dir_all(&dir).unwrap();
        let _frontend = frontend(&path, 80, 24).await;
        let result = tokio::time::timeout(Duration::from_secs(3), recorder)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_err());
        assert!(!dir.exists());
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn detached_output_is_drained_without_replay() {
        let directory = Directory::new();
        let task = start(&directory, "dd if=/dev/zero bs=65536 count=64 2>/dev/null; touch drained; read line; printf 'FRESH'; read line").await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !directory.0.join("drained").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let mut stream = frontend(&directory.socket(), 80, 24).await;
        write_frame(&mut stream, &(INPUT, b"go\n".to_vec()))
            .await
            .unwrap();
        let output = until(&mut stream, "FRESH").await;
        assert!(!output.contains('\0'));
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn a_briefly_slow_frontend_stays_attached_through_a_burst() {
        let directory = Directory::new();
        let task = start(
            &directory,
            "read line; dd if=/dev/zero bs=4096 count=512 2>/dev/null | tr '\\0' x; printf 'DONE'; read line",
        )
        .await;
        let path = directory.socket();
        let mut stream = frontend(&path, 80, 24).await;
        write_frame(&mut stream, &(INPUT, b"go\n".to_vec()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Only the tail is searched: the burst is too long to rescan per frame.
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut tail = Vec::new();
            loop {
                let (kind, bytes) = read_frame(&mut stream).await.unwrap();
                assert_eq!(kind, OUTPUT);
                tail.extend_from_slice(&bytes);
                if tail.windows(4).any(|w| w == b"DONE") {
                    break;
                }
                tail.drain(..tail.len().saturating_sub(3));
            }
        })
        .await
        .unwrap();
        assert!(status(&path).await.unwrap().attached);
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn reattach_resize_controls_and_single_lease() {
        let directory = Directory::new();
        let task = start(&directory, "while read line; do stty size; done").await;
        let path = directory.socket();
        let mut first = frontend(&path, 91, 37).await;
        assert!(status(&path).await.unwrap().attached);
        let mut second = connect(&path).await.unwrap();
        write_frame(&mut second, &(ATTACH, vec![0, 80, 0, 24]))
            .await
            .unwrap();
        assert_eq!(read_frame(&mut second).await.unwrap().0, ERROR);
        write_frame(&mut first, &(INPUT, b"size\n".to_vec()))
            .await
            .unwrap();
        until(&mut first, "37 91").await;
        write_frame(&mut first, &(RESIZE, vec![0, 99, 0, 42]))
            .await
            .unwrap();
        write_frame(&mut first, &(INPUT, b"size\n".to_vec()))
            .await
            .unwrap();
        until(&mut first, "42 99").await;
        let mut control = connect(&path).await.unwrap();
        write_frame(&mut control, &(MINIMISE, vec![]))
            .await
            .unwrap();
        assert_eq!(read_frame(&mut control).await.unwrap().0, MINIMISE);
        assert_eq!(read_frame(&mut first).await.unwrap().0, MINIMISE);
        detached(&path).await;
        let mut again = frontend(&path, 75, 25).await;
        write_frame(&mut again, &(INPUT, b"size\n".to_vec()))
            .await
            .unwrap();
        until(&mut again, "25 75").await;
        drop(again);
        detached(&path).await;
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn startup_waits_for_a_terminal_and_delivers_failure_output_and_exit_status() {
        let directory = Directory::new();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("echo started > started; printf 'startup-failure'; exit 7")
            .current_dir(&directory.0);
        let task = tokio::spawn(host_inner(directory.socket(), command, true));
        tokio::time::timeout(Duration::from_secs(5), async {
            while status(&directory.socket()).await.is_err() {
                assert!(!task.is_finished());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!directory.0.join("started").exists());
        let mut stream = frontend(&directory.socket(), 80, 24).await;
        assert!(
            until(&mut stream, "startup-failure")
                .await
                .contains("startup-failure")
        );
        let (kind, code) = read_frame(&mut stream).await.unwrap();
        assert_eq!(kind, EXIT);
        assert_eq!(i32::from_be_bytes(code.try_into().unwrap()), 7);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!directory.socket().exists());
    }

    #[tokio::test]
    async fn spawn_failure_refuses_the_initial_attach() {
        let directory = Directory::new();
        let socket = directory.socket();
        let command = Command::new(directory.0.join("missing-worker"));
        let host = tokio::spawn(host_inner(socket.clone(), command, true));
        tokio::time::timeout(Duration::from_secs(5), async {
            while status(&socket).await.is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let error = attach_stream(&socket, vec![0, 80, 0, 24])
                .await
                .unwrap_err();
            assert!(error.to_string().contains("could not start session worker"));
            assert!(host.await.unwrap().is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn reattach_retries_the_busy_lease_without_displacing_its_owner() {
        let directory = Directory::new();
        let socket = directory.socket();
        let host = start(&directory, "read line").await;
        let terminal = frontend(&socket, 80, 24).await;
        let error = attach_stream(&socket, vec![0, 80, 0, 24])
            .await
            .unwrap_err();
        assert_eq!(error.to_string().as_bytes(), BUSY);

        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            drop(terminal);
        });
        let mut reopened = attach_stream(&socket, vec![0, 80, 0, 24]).await.unwrap();
        release.await.unwrap();
        write_frame(&mut reopened, &(INPUT, b"quit\n".to_vec()))
            .await
            .unwrap();
        host.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_recorded_failure_arrives_with_the_exit_status_and_is_removed() {
        let directory = Directory::new();
        let socket = directory.socket();
        let task = start(
            &directory,
            &format!(
                "read line; printf 'session x is open in another bhai\\n' > '{}.err'; exit 1",
                socket.display()
            ),
        )
        .await;
        let mut stream = frontend(&socket, 80, 24).await;
        write_frame(&mut stream, &(INPUT, b"go\n".to_vec()))
            .await
            .unwrap();
        let exit = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (kind, bytes) = read_frame(&mut stream).await.unwrap();
                if kind == EXIT {
                    return bytes;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(i32::from_be_bytes(exit[..4].try_into().unwrap()), 1);
        assert_eq!(&exit[4..], b"session x is open in another bhai\n");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!failure_path(&socket).exists());
    }

    #[tokio::test]
    async fn a_detached_start_runs_unattended_and_keeps_an_unseen_failure() {
        let directory = Directory::new();
        let socket = directory.socket();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("echo started > started; read line; stty size; read line")
            .current_dir(&directory.0);
        let task = tokio::spawn(host_inner(socket.clone(), command, false));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !directory.0.join("started").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!status(&socket).await.unwrap().attached);
        let mut stream = frontend(&socket, 81, 23).await;
        write_frame(&mut stream, &(INPUT, b"size\n".to_vec()))
            .await
            .unwrap();
        until(&mut stream, "23 81").await;
        write_frame(&mut stream, &(INPUT, b"quit\n".to_vec()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let directory = Directory::new();
        let socket = directory.socket();
        let command = {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(format!(
                "printf 'no model configured\\n' > '{}.err'; exit 1",
                socket.display()
            ));
            command
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            host_inner(socket.clone(), command, false),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!socket.exists());
        assert_eq!(take_failure_text(&socket), "no model configured");
        assert!(!failure_path(&socket).exists());
    }

    #[test]
    fn failures_and_panics_are_recorded_beside_the_socket() {
        let directory = Directory::new();
        let socket = directory.socket();
        record_failure(&socket, "first");
        record_failure(&socket, "second");
        let mode = fs::metadata(failure_path(&socket)).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(take_failure(&socket), b"first\nsecond\n");
        assert!(take_failure(&socket).is_empty());
    }

    #[tokio::test]
    async fn worker_exit_closes_frontend_and_cleans_socket() {
        let directory = Directory::new();
        let task = start(&directory, "read line; exit 0").await;
        let mut stream = frontend(&directory.socket(), 80, 24).await;
        write_frame(&mut stream, &(INPUT, b"quit\n".to_vec()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while read_frame(&mut stream).await.is_ok() {}
        })
        .await
        .unwrap();
        assert!(!directory.socket().exists());
    }

    #[tokio::test]
    async fn permissions_symlinks_and_path_length_are_checked() {
        use std::os::unix::fs::symlink;
        let directory = Directory::new();
        let path = directory.socket();
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(check_path(&path, true).is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(connect(&path).await.is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(connect(&path).await.is_err());
        fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o700)).unwrap();
        let alias = directory.0.join("alias");
        symlink(&path, &alias).unwrap();
        assert!(connect(&alias).await.is_err());
        assert!(check_path(&directory.0.join("x".repeat(104)), false).is_err());
        drop(listener);
        // A symlinked ancestor, as a symlinked HOME is, is named in the refusal.
        let real = directory.0.join("real");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(real.join("t").parent().unwrap())
            .unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(real.join("t"))
            .unwrap();
        let home = directory.0.join("home");
        symlink(&real, &home).unwrap();
        let error = check_path(&home.join("t/s.sock"), false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("{} is a symlink to ", home.display())),
            "{error}"
        );
    }

    #[tokio::test]
    async fn supervisor_cancellation_stops_worker() {
        let directory = Directory::new();
        let task = start(
            &directory,
            "echo $$ > worker.pid; while read line; do :; done",
        )
        .await;
        let pid = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(text) = fs::read_to_string(directory.0.join("worker.pid"))
                    && let Ok(pid) = text.trim().parse::<i32>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                // SAFETY: signal zero checks existence without changing the process.
                if unsafe { libc::kill(pid, 0) } == -1 {
                    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!directory.socket().exists());
    }

    #[test]
    fn fake_redraw_worker() {
        use std::io::BufRead;
        if std::env::var_os("BHAI_TEST_TERMINAL_WORKER").is_none() {
            return;
        }
        extern "C" fn redraw(_: libc::c_int) {
            // SAFETY: write is async-signal-safe; this static byte slice remains valid.
            unsafe {
                libc::write(1, b"REDRAW".as_ptr().cast(), 6);
            }
        }
        // The first attach arrives while SIGUSR1 is still inherited as ignored.
        std::thread::sleep(Duration::from_millis(200));
        // SAFETY: the handler only writes a fixed marker to stdout.
        unsafe {
            libc::signal(libc::SIGUSR1, redraw as *const () as libc::sighandler_t);
        }
        fs::write("ready", "").unwrap();
        for line in io::stdin().lock().lines() {
            if line.unwrap() == "quit" {
                break;
            }
        }
    }

    #[tokio::test]
    async fn startup_signal_is_safe_and_reattach_requests_redraw() {
        let directory = Directory::new();
        let path = directory.socket();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "terminal_host::tests::fake_redraw_worker",
                "--nocapture",
            ])
            .env("BHAI_TEST_TERMINAL_WORKER", "1")
            .current_dir(&directory.0);
        let task = tokio::spawn(host_command(path.clone(), command));
        tokio::time::timeout(Duration::from_secs(5), async {
            while status(&path).await.is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let first = frontend(&path, 80, 24).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !directory.0.join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(first);
        detached(&path).await;
        let mut second = frontend(&path, 90, 30).await;
        until(&mut second, "REDRAW").await;
        write_frame(&mut second, &(INPUT, b"quit\n".to_vec()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    fn terminal_flags(fd: libc::c_int) -> libc::tcflag_t {
        let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr initializes termios on success for this live PTY.
        assert_eq!(unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) }, 0);
        // SAFETY: tcgetattr succeeded.
        unsafe { termios.assume_init().c_lflag }
    }

    #[test]
    fn fake_frontend() {
        let Some(path) = std::env::var_os("BHAI_TEST_TERMINAL_FRONTEND") else {
            return;
        };
        let before = terminal_flags(0);
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(attach(Path::new(&path)))
            .unwrap();
        // Restoring canonical mode can set the kernel's pending-input flag.
        assert_eq!(terminal_flags(0) & !libc::PENDIN, before & !libc::PENDIN);
    }

    #[tokio::test]
    async fn frontend_exits_with_idle_input_and_restores_terminal() {
        let directory = Directory::new();
        let path = directory.socket();
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let (master, slave) = pty().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "terminal_host::tests::fake_frontend",
                "--nocapture",
            ])
            .env("BHAI_TEST_TERMINAL_FRONTEND", &path)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()))
            .kill_on_drop(true);
        // SAFETY: only async-signal-safe process setup runs in pre_exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(command);
        let (mut client, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            exited = child.wait() => {
                let mut bytes = [0; 8192];
                let n = fd_read(&master, &mut bytes).await.unwrap();
                panic!("frontend exited before connect: {exited:?}: {}", String::from_utf8_lossy(&bytes[..n]));
            }
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("frontend did not connect"),
        };
        assert_eq!(
            read_frame(&mut client).await.unwrap(),
            (ATTACH, vec![0, 80, 0, 24])
        );
        write_frame(&mut client, &(OK, vec![])).await.unwrap();
        write_frame(&mut client, &(MINIMISE, vec![])).await.unwrap();
        let mut output = Vec::new();
        let mut bytes = [0; 8192];
        // Consume terminal output while waiting, just as the real terminal does.
        let exited = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    exited = child.wait() => break exited.unwrap(),
                    read = fd_read(&master, &mut bytes) => {
                        match read {
                            Ok(0) => break child.wait().await.unwrap(),
                            Ok(n) => output.extend_from_slice(&bytes[..n]),
                            Err(error) if error.raw_os_error() == Some(libc::EIO) => break child.wait().await.unwrap(),
                            Err(error) => panic!("terminal output: {error}"),
                        }
                    }
                }
            }
        })
        .await;
        assert!(
            exited.is_ok(),
            "frontend did not exit: {}",
            String::from_utf8_lossy(&output)
        );
        let exited = exited.unwrap();
        while let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(50), fd_read(&master, &mut bytes)).await
        {
            if n == 0 {
                break;
            }
            output.extend_from_slice(&bytes[..n]);
        }
        let output = String::from_utf8_lossy(&output);
        assert!(exited.success(), "frontend exited: {exited}: {output}");
        for sequence in [
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b[<999u",
            "\x1b[?1006l",
            "\x1b[?2004l",
            "\x1b[?1004l",
        ] {
            assert!(output.contains(sequence));
        }
    }

    #[test]
    fn a_full_frontend_input_queue_is_cancellable() {
        let (send, incoming) = mpsc::channel(1);
        send.try_send(Ok(vec![1])).unwrap();
        let (wake, _stop) = std::os::unix::net::UnixStream::pair().unwrap();
        let thread = std::thread::spawn(move || {
            assert!(send.blocking_send(Ok(vec![2])).is_err());
        });
        drop(TerminalInput {
            incoming,
            wake,
            thread: Some(thread),
        });
    }

    #[tokio::test]
    async fn pending_terminal_input_is_cancellable() {
        let (master, _slave) = pty().unwrap();
        let task = tokio::spawn(async move {
            let mut bytes = [0; 16];
            fd_read(&master, &mut bytes).await
        });
        tokio::task::yield_now().await;
        task.abort();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap_err()
                .is_cancelled()
        );
    }

    #[tokio::test]
    async fn oversized_frames_are_rejected() {
        let (mut writer, mut reader) = tokio::io::duplex(16);
        writer.write_u8(INPUT).await.unwrap();
        writer.write_u32(MAX_FRAME as u32 + 1).await.unwrap();
        assert_eq!(
            read_frame(&mut reader).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
