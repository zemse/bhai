//! Run a shell command, after permission-policy approval. One still running when the call
//! yields stays alive as a session, which `write_stdin` polls or types into.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::Notify;

use super::{BoxFuture, Live, Tool, string_arg, truncate};
use crate::sandbox::Sandbox;

pub(crate) mod spill;

pub const NAME: &str = "bash";

/// The timeout represented by legacy results and the one-shot test runner.
const TIMEOUT: Duration = Duration::from_secs(120);
/// How long a call waits before handing back a session, unless it says otherwise.
const YIELD: Duration = Duration::from_secs(10);
/// The bounds on the `yield_time_ms` a call may ask for.
const YIELD_MIN: Duration = Duration::from_millis(250);
const YIELD_MAX: Duration = Duration::from_secs(1800);
/// Sessions kept running at once; past this the one used least recently is killed.
const MAX_SESSIONS: usize = 16;
/// The terminal a `tty` session gets.
const TTY_ROWS: u16 = 24;
const TTY_COLS: u16 = 80;
/// How often live output reaches the UI, and how soon an interrupt is noticed.
const TICK: Duration = Duration::from_millis(50);
/// How long the output is drained after the command itself has exited. A backgrounded
/// grandchild inherits its pipe and holds it open, so waiting for the end of file waits
/// for that job instead of for the command.
const DRAIN: Duration = Duration::from_millis(100);
/// Bytes kept from each end of the output, so both ends fit well inside
/// [`super::MAX_OUTPUT`].
const KEEP: usize = super::MAX_OUTPUT / 4;
/// Bytes of a session's latest output kept for the background list, apart from what a
/// poll takes.
const RECENT: usize = 4096;
/// How each result starts, which is how [`outcome`] reads it back.
const EXIT: &str = "exit code: ";
const KILLED: &str = "killed by signal";
const TIMED_OUT: &str = "Command timed out";
const UNSTARTED: &str = "Could not start the command";
const RUNNING: &str = "Process running with session ID ";
/// What the last line of a result starts with: the lines the command printed in all and
/// how long it ran, so a result cut in the middle still says how much it was.
const TRAILER: &str = "[output: ";

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed(i32),
    Killed,
    TimedOut,
    Unstarted,
    /// Still running, as this session.
    Running(u32),
}

impl Outcome {
    pub fn ok(self) -> bool {
        matches!(self, Outcome::Succeeded | Outcome::Running(_))
    }

    pub fn label(self) -> String {
        match self {
            Outcome::Succeeded => "succeeded".to_string(),
            Outcome::Failed(code) => format!("failed, exit {code}"),
            Outcome::Killed => "killed by a signal".to_string(),
            Outcome::TimedOut => format!("timed out after {}s", TIMEOUT.as_secs()),
            Outcome::Unstarted => "could not start".to_string(),
            Outcome::Running(id) => format!("still running as session {id}"),
        }
    }
}

/// How the command behind a result the model was given ended, or `None` when the
/// result is not one this tool wrote.
pub fn outcome(output: &str) -> Option<Outcome> {
    let first = output.lines().next().unwrap_or_default();
    if let Some(code) = first.strip_prefix(EXIT) {
        return match code {
            "0" => Some(Outcome::Succeeded),
            KILLED => Some(Outcome::Killed),
            code => code.parse().ok().map(Outcome::Failed),
        };
    }
    if let Some(id) = first.strip_prefix(RUNNING) {
        return id.parse().ok().map(Outcome::Running);
    }
    if first.starts_with(TIMED_OUT) {
        return Some(Outcome::TimedOut);
    }
    first.starts_with(UNSTARTED).then_some(Outcome::Unstarted)
}

pub struct Bash;

impl Tool for Bash {
    fn name(&self) -> &str {
        NAME
    }

    fn schema(&self) -> Value {
        tool_schema()
    }

    fn needs_approval(&self) -> bool {
        true
    }

    fn describe(&self, args: &Value) -> Result<String, String> {
        let command = parse_command(args)?;
        parse_yield(args)?;
        let mut summary = match parse_workdir(args)? {
            Some(dir) => format!("{command}  (in {dir})"),
            None => command,
        };
        if parse_tty(args)? {
            summary.push_str("  (tty)");
        }
        Ok(summary)
    }

    fn execute<'a>(&'a self, args: &'a Value) -> BoxFuture<'a, (String, bool)> {
        static NEVER: AtomicBool = AtomicBool::new(false);
        let live = Live {
            progress: &|_| {},
            cancel: &NEVER,
            conversation: None,
        };
        self.execute_live(args, live)
    }

    fn execute_live<'a>(
        &'a self,
        args: &'a Value,
        live: Live<'a>,
    ) -> BoxFuture<'a, (String, bool)> {
        Box::pin(async move {
            let parsed = parse_command(args).and_then(|c| {
                Ok((
                    c,
                    parse_workdir(args)?,
                    parse_yield(args)?,
                    parse_tty(args)?,
                ))
            });
            match parsed {
                Ok((command, dir, wait, tty)) => {
                    (start(&command, dir, wait, tty, live).await, true)
                }
                Err(e) => (e, false),
            }
        })
    }
}

fn tool_schema() -> Value {
    let description = format!(
        "Run a shell command with `bash -lc` in the current working directory, or in \
    `workdir` when given, and return its combined stdout and stderr plus the exit code. The permission policy reviews each command \
    before it runs; a rejected command does not execute. Use absolute paths. A command still \
    running after `yield_time_ms` keeps running as a session: the result starts `Process running \
    with session ID N` and holds the output so far, and `write_stdin` polls it for more or, \
    for a `tty` session, types into it. Use that for dev servers, watchers, long builds and \
    REPLs. Where `wait` is offered, a session that exits unpolled arrives as a message with \
    its result, so call `wait` rather than polling just to learn it ended. A job sent to the background with `&` must redirect its output to a file, since \
    it inherits this command's own. Temporary files belong in $BHAI_SCRATCH_DIR, also set \
    as TMPDIR; $BHAI_SESSION_DIR holds this session's state.{}{}{}",
        crate::sandbox::active().map_or("", Sandbox::describe),
        crate::egress::active().map_or("", crate::egress::Proxy::describe),
        match crate::askpass::active() {
            true =>
                " For root, use `sudo -A`: it asks the user for their password, which you never see.",
            false => "",
        }
    );
    json!({
        "type": "function",
        "name": NAME,
        "description": description,
        "strict": false,
        "parameters": {
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The shell command to run."
                },
                "workdir": {
                    "type": "string",
                    "description": "Directory to run the command in, instead of `cd dir && ...`. \
    A relative path is taken from the current working directory."
                },
                "yield_time_ms": {
                    "type": "integer",
                    "description": "How long to wait for the command to finish before \
    returning a session ID, 250 to 1800000. Defaults to 10000. Returns early on exit and \
    streams output while waiting. For slow builds or installs, choose an expected duration \
    such as 120000 to 300000 rather than repeatedly polling short waits."
                },
                "tty": {
                    "type": "boolean",
                    "description": "Run in a terminal, so `write_stdin` can type into it: for \
    REPLs, prompts and debuggers. Without it stdin is empty."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }
    })
}

/// Pull the command out of a call's arguments.
fn parse_command(args: &Value) -> Result<String, String> {
    string_arg(args, "command")
        .filter(|c| !c.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| "missing required string field `command`.".to_string())
}

/// The directory the call asks to run in: `None` when it names none, an error when it
/// names something that is not a directory.
fn parse_workdir(args: &Value) -> Result<Option<&str>, String> {
    let dir = match args.get("workdir") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(dir)) => dir.as_str(),
        Some(_) => return Err("`workdir` must be a string.".to_string()),
    };
    if dir.is_empty() {
        return Ok(None);
    }
    match std::path::Path::new(dir).is_dir() {
        true => Ok(Some(dir)),
        false => Err(format!("`workdir` {dir} is not a directory.")),
    }
}

/// How long the call waits before yielding, clamped to the bounds.
fn parse_yield(args: &Value) -> Result<Duration, String> {
    parse_millis(args, YIELD, YIELD_MIN, YIELD_MAX)
}

/// `yield_time_ms` as a duration in `min..=max`, or `default` when absent.
pub(crate) fn parse_millis(
    args: &Value,
    default: Duration,
    min: Duration,
    max: Duration,
) -> Result<Duration, String> {
    match args.get("yield_time_ms") {
        None | Some(Value::Null) => Ok(default),
        Some(ms) => ms
            .as_u64()
            .map(|ms| Duration::from_millis(ms).clamp(min, max))
            .ok_or_else(|| "`yield_time_ms` must be a non-negative integer.".to_string()),
    }
}

fn parse_tty(args: &Value) -> Result<bool, String> {
    match args.get("tty") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(tty)) => Ok(*tty),
        Some(_) => Err("`tty` must be a boolean.".to_string()),
    }
}

/// A direct command uses the same process table as a model's bash call.
pub struct Typed {
    pub id: u32,
    proc: Arc<tokio::sync::Mutex<Proc>>,
}

impl Typed {
    pub fn start(command: &str, session: &str, output: &std::path::Path) -> Result<Self, String> {
        let capture =
            Capture::open(output).map_err(|e| format!("could not save shell output: {e}"))?;
        let proc = Proc::spawn_captured(command, session, capture)?;
        let id = keep(command, proc);
        let proc = sessions()
            .live
            .get(&id)
            .map(|s| Arc::clone(&s.proc))
            .ok_or_else(|| "shell session was evicted before it could start".to_string())?;
        Ok(Self { id, proc })
    }

    /// A background request releases the waiter, not the process or its output reader.
    pub async fn wait(self, mut background: tokio::sync::oneshot::Receiver<()>) -> String {
        static NEVER: AtomicBool = AtomicBool::new(false);
        let live = Live {
            progress: &|_| {},
            cancel: &NEVER,
            conversation: None,
        };
        let mut proc = self.proc.lock().await;
        let started = proc.started;
        let waited = loop {
            tokio::select! {
                result = proc.wait(tokio::time::Instant::now() + YIELD_MAX, live) => {
                    if matches!(result, Ok(None)) {
                        continue;
                    }
                    break result;
                }
                request = &mut background => {
                    if request.is_ok() {
                        break Ok(None);
                    }
                    // A dropped owner stops a foreground command rather than orphaning it.
                    kill_group(proc.group);
                    break proc.child.wait().await.map(Some);
                }
            }
        };
        let taken = proc.take();
        match waited {
            Ok(None) => running(self.id, &taken, started.elapsed()),
            result => {
                sessions().live.remove(&self.id);
                match result {
                    Ok(Some(status)) => format_output(&taken, status, started.elapsed()),
                    Err(e) => format!("Could not wait for shell command: {e}"),
                    Ok(None) => unreachable!(),
                }
            }
        }
    }
}

#[cfg(test)]
async fn run(command: &str, workdir: Option<&str>, live: Live<'_>) -> String {
    run_in(command, workdir, None, live).await
}

/// Run `command` until it exits or the clock runs out, and kill it in the latter case.
#[cfg(test)]
async fn run_in(
    command: &str,
    workdir: Option<&str>,
    sandbox: Option<&Sandbox>,
    live: Live<'_>,
) -> String {
    let started = Instant::now();
    let mut proc = match Proc::spawn(
        command,
        workdir,
        sandbox,
        false,
        live.conversation.map(|c| c.id),
    ) {
        Err(e) => return e,
        Ok(proc) => proc,
    };
    let until = tokio::time::Instant::now() + TIMEOUT;
    match proc.wait(until, live).await {
        Err(e) => format!("{UNSTARTED}: {e}"),
        Ok(Some(status)) => format_output(&proc.take(), status, started.elapsed()),
        Ok(None) => {
            kill_group(proc.group);
            proc.status = proc.child.wait().await.ok();
            let taken = proc.take();
            // What it printed before the clock ran out is still what it was doing.
            format!(
                "{TIMED_OUT} after {}s and was killed. Run something shorter, or send it to \
the background with its output redirected to a file and poll that.\n{}{}",
                TIMEOUT.as_secs(),
                body(&taken),
                trailer(&taken, started.elapsed())
            )
        }
    }
}

/// Run `command` for up to `wait`, and keep it as a session if it is still running then.
async fn start(
    command: &str,
    workdir: Option<&str>,
    wait: Duration,
    tty: bool,
    live: Live<'_>,
) -> String {
    let started = Instant::now();
    let mut proc = match Proc::spawn(
        command,
        workdir,
        crate::sandbox::active(),
        tty,
        live.conversation.map(|c| c.id),
    ) {
        Err(e) => return e,
        Ok(proc) => proc,
    };
    match proc.wait(tokio::time::Instant::now() + wait, live).await {
        Err(e) => format!("{UNSTARTED}: {e}"),
        Ok(Some(status)) => format_output(&proc.take(), status, started.elapsed()),
        Ok(None) => {
            let taken = proc.take();
            let id = keep(command, proc);
            running(id, &taken, started.elapsed())
        }
    }
}

/// Output kept from a command: the first [`KEEP`] bytes and the last [`KEEP`], with
/// what fell between them counted. Unbounded, a runaway command fills memory until the
/// process dies and nobody reads a word of it.
#[derive(Default)]
struct Kept {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    dropped: usize,
    /// Newlines seen, trimmed ones included.
    newlines: usize,
    last: Option<u8>,
    /// Read from a terminal, so escape sequences and carriage returns come out.
    tty: bool,
}

impl Kept {
    fn new(tty: bool) -> Self {
        Self {
            tty,
            ..Self::default()
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let Some(&last) = bytes.last() else {
            return;
        };
        self.newlines += bytes.iter().filter(|&&b| b == b'\n').count();
        self.last = Some(last);
        let room = KEEP.saturating_sub(self.head.len()).min(bytes.len());
        let (head, rest) = bytes.split_at(room);
        self.head.extend_from_slice(head);
        self.tail.extend(rest.iter().copied());
        if self.tail.len() > KEEP {
            let over = self.tail.len() - KEEP;
            self.tail.drain(..over);
            self.dropped += over;
        }
    }

    /// Lines printed, a last one without its newline counted.
    fn lines(&self) -> usize {
        self.newlines + usize::from(self.last.is_some_and(|b| b != b'\n'))
    }

    /// The text kept, known secrets blanked, a value the gap cut in two included.
    fn text(&self) -> String {
        let decode = |bytes: &[u8]| {
            let text = String::from_utf8_lossy(bytes);
            match self.tty {
                true => plain(&text),
                false => text.into_owned(),
            }
        };
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        if self.dropped == 0 {
            let all = [self.head.as_slice(), &tail].concat();
            return crate::redact::apply(&decode(&all)).into_owned();
        }
        let (head, tail) = crate::redact::apply_around_gap(&decode(&self.head), &decode(&tail));
        format!(
            "{head}\n\n[... {} bytes trimmed ...]\n\n{tail}",
            self.dropped
        )
    }
}

/// Terminal output as the text it shows: escape sequences dropped, and a line a carriage
/// return went back over kept as it was last drawn.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters and intermediates up to a final byte.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC and the other strings run to BEL or ST.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                // A character set designation takes one more character.
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                }
                _ => {}
            },
            '\u{7}' => {}
            _ => out.push(c),
        }
    }
    let lines: Vec<&str> = out
        .split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            line.rsplit('\r')
                .find(|s| !s.is_empty())
                .unwrap_or_default()
        })
        .collect();
    lines.join("\n")
}

/// What the reader has taken from the command's output so far.
struct Shared {
    /// Stdout and stderr together, as the command wrote them.
    output: Kept,
    /// Read but not yet shown live, its last [`KEEP`] bytes at most: a session nobody
    /// polls is not flushed, so uncapped it grows for as long as the command prints.
    pending: Vec<u8>,
    /// The output is not yet at end of file.
    open: bool,
    /// The last [`RECENT`] bytes of the output as it arrived; reading them takes
    /// nothing from the next poll.
    recent: std::collections::VecDeque<u8>,
    /// Bytes have fallen off the front of `recent`.
    recent_cut: bool,
    /// Release a polling wait so the user's stop can acquire the proc.
    stopping: bool,
    /// Everything the command printed, redacted, for a result too long to show whole;
    /// `None` without a session to save it in, and in private mode.
    spill: Option<spill::Spill>,
}

/// A running command and the task reading its output. Reading goes on between calls,
/// so a command that prints while nobody polls it never blocks on a full pipe.
struct Proc {
    child: Child,
    group: Option<u32>,
    tty: bool,
    /// The terminal's master side, which typing goes to; `None` without a terminal.
    input: Option<tokio::fs::File>,
    shared: Arc<Mutex<Shared>>,
    /// Woken when the output reaches its end.
    closed: Arc<Notify>,
    reader: tokio::task::JoinHandle<()>,
    status: Option<ExitStatus>,
    drained_by: Option<tokio::time::Instant>,
    started: Instant,
    captured: bool,
    /// Held while the command lives: its sudo can ask only while it is registered.
    _asking: Option<crate::askpass::Call>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        if self.status.is_none() {
            kill_group(self.group);
        }
        self.reader.abort();
    }
}

type Pipe = Box<dyn AsyncRead + Unpin + Send>;

#[derive(Clone)]
struct Capture(Arc<tokio::sync::Mutex<tokio::fs::File>>);

impl Capture {
    fn open(path: &std::path::Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        crate::privacy::writable()?;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        Ok(Self(Arc::new(tokio::sync::Mutex::new(
            tokio::fs::File::from_std(file),
        ))))
    }

    async fn write(&self, text: &str) -> io::Result<()> {
        let mut file = self.0.lock().await;
        file.write_all(text.as_bytes()).await?;
        file.flush().await
    }
}

impl Proc {
    /// Start `bash -lc command`, in its own process group, with stdin empty or, for a
    /// `tty`, on a terminal of its own.
    /// The error is the whole result the call returns.
    fn spawn(
        command: &str,
        workdir: Option<&str>,
        sandbox: Option<&Sandbox>,
        tty: bool,
        session: Option<&str>,
    ) -> Result<Self, String> {
        // On Linux it holds the Landlock ruleset the child applies, until the spawn.
        let shell = sandbox
            .map(Sandbox::bash)
            .transpose()
            .map_err(|e| format!("{UNSTARTED} in the sandbox: {e}"))?;
        let asking = crate::askpass::register(command);
        Self::spawn_in(command, workdir, shell, asking, tty, session, None)
            .map_err(|e| format!("{UNSTARTED}: {e}"))
    }

    fn spawn_captured(command: &str, session: &str, capture: Capture) -> Result<Self, String> {
        let shell = crate::sandbox::active()
            .map(Sandbox::bash)
            .transpose()
            .map_err(|e| format!("{UNSTARTED} in the sandbox: {e}"))?;
        Self::spawn_in(
            command,
            None,
            shell,
            crate::askpass::register(command),
            false,
            Some(session),
            Some(capture),
        )
        .map_err(|e| format!("{UNSTARTED}: {e}"))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_in(
        command: &str,
        workdir: Option<&str>,
        mut shell: Option<crate::sandbox::Shell>,
        asking: Option<crate::askpass::Call>,
        tty: bool,
        session: Option<&str>,
        capture: Option<Capture>,
    ) -> io::Result<Self> {
        let mut plain = Command::new("bash");
        let bash = match &mut shell {
            Some(shell) => &mut shell.command,
            None => &mut plain,
        };
        crate::childenv::scrub(bash);
        let configured = crate::childenv::configured();
        configured.apply(bash);
        crate::childenv::non_interactive(bash);
        let mut spill = None;
        if let Some(session) = session {
            let cwd = std::env::current_dir()?;
            let scratch = crate::sessions::scratch_dir(&cwd, session);
            crate::sessions::private_dir(&scratch)?;
            bash.env(
                "BHAI_SESSION_DIR",
                crate::sessions::state_dir(&cwd, session),
            )
            .env("BHAI_SCRATCH_DIR", &scratch)
            .env("TMPDIR", &scratch);
            // A captured command already saves all of it.
            if capture.is_none() && !crate::privacy::active() {
                spill = Some(spill::Spill::new(scratch.join(spill::OUTPUT)));
            }
        }
        if let Some(proxy) = crate::egress::active() {
            proxy.apply(bash);
        }
        if let Some(call) = &asking {
            call.env(bash);
        }
        if let Some(dir) = workdir {
            bash.current_dir(dir);
        }
        bash.arg("-lc")
            .arg(configured.script(command))
            .kill_on_drop(true);
        let (child, pipe, input): (Child, Pipe, _) = if tty {
            let (master, slave) = open_pty()?;
            bash.stdin(Stdio::from(slave.try_clone()?))
                .stdout(Stdio::from(slave.try_clone()?))
                .stderr(Stdio::from(slave));
            controlling_terminal(bash);
            let child = bash.spawn()?;
            // The command holds copies of the terminal's slave side; while they are open,
            // the master never reads the end of file.
            drop((shell, plain));
            let master = std::fs::File::from(master);
            let reader = tokio::fs::File::from_std(master.try_clone()?);
            (
                child,
                Box::new(reader),
                Some(tokio::fs::File::from_std(master)),
            )
        } else {
            // One pipe for both streams, so the output reads in the order it was written.
            let (reader, writer) = io::pipe()?;
            let child = bash
                .stdin(Stdio::null())
                .stdout(Stdio::from(writer.try_clone()?))
                .stderr(Stdio::from(writer))
                .process_group(0)
                .spawn()?;
            // As with a terminal, the command's copies of the write side keep the pipe open.
            drop((shell, plain));
            let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())?;
            (child, Box::new(reader), None)
        };
        let shared = Arc::new(Mutex::new(Shared {
            output: Kept::new(tty),
            pending: Vec::new(),
            open: true,
            recent: std::collections::VecDeque::new(),
            recent_cut: false,
            stopping: false,
            spill,
        }));
        let closed = Arc::new(Notify::new());
        let reader = read_into(
            pipe,
            tty,
            Arc::clone(&shared),
            Arc::clone(&closed),
            capture.clone(),
            child.id(),
        );
        Ok(Self {
            group: child.id(),
            child,
            tty,
            input,
            shared,
            closed,
            reader,
            status: None,
            drained_by: None,
            started: Instant::now(),
            captured: capture.is_some(),
            _asking: asking,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait for the command to exit, passing output on at most every `TICK`, until
    /// `until`, when `None` says it is still running. An interrupt kills the process
    /// group. Once the command itself has exited its output is only drained for `DRAIN`,
    /// since a backgrounded grandchild inherits the pipe and never closes it.
    /// Captured direct commands keep draining until EOF or the next yield.
    async fn wait(
        &mut self,
        until: tokio::time::Instant,
        live: Live<'_>,
    ) -> io::Result<Option<ExitStatus>> {
        let mut tick = tokio::time::interval(TICK);
        loop {
            if self.lock().stopping {
                self.flush(live.progress);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "session stopped by the user",
                ));
            }
            let now = tokio::time::Instant::now();
            if let Some(status) = self.status
                && (!self.lock().open
                    || (!self.captured && self.drained_by.is_some_and(|at| now >= at)))
            {
                self.flush(live.progress);
                return Ok(Some(status));
            }
            if now >= until {
                self.flush(live.progress);
                return Ok(None);
            }
            tokio::select! {
                exit = self.child.wait(), if self.status.is_none() => {
                    self.status = Some(exit?);
                    self.drained_by = Some(tokio::time::Instant::now() + DRAIN);
                }
                _ = self.closed.notified() => {}
                _ = tokio::time::sleep_until(until), if self.status.is_none() => {}
                _ = tick.tick() => {
                    if live.cancel.load(Ordering::Relaxed) {
                        kill_group(self.group);
                        if self.status.is_none() {
                            self.status = Some(self.child.wait().await?);
                        }
                        self.flush(live.progress);
                        return Ok(self.status);
                    }
                    self.flush(live.progress);
                }
            }
        }
    }

    fn flush(&self, progress: &(dyn Fn(String) + Send + Sync)) {
        let tty = self.tty;
        flush(&mut self.lock().pending, progress, tty);
    }

    /// The output read since the last take. Reader tasks cannot see the conversation's
    /// privacy, so it is read here, on the caller's task.
    fn take(&mut self) -> Taken {
        let tty = self.tty;
        let private = crate::privacy::active();
        let mut shared = self.lock();
        Taken {
            output: std::mem::replace(&mut shared.output, Kept::new(tty)),
            saved: shared.spill.as_mut().and_then(|s| s.take(private)),
        }
    }
}

/// Read `pipe` into `shared` until its end, which a read error also counts as: a
/// terminal's master side fails with `EIO` once the command is gone.
fn read_into(
    mut pipe: Pipe,
    tty: bool,
    shared: Arc<Mutex<Shared>>,
    closed: Arc<Notify>,
    capture: Option<Capture>,
    group: Option<u32>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        let mut redactor = crate::redact::Stream::default();
        let capturing = capture.is_some();
        let spilling = shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spill
            .is_some();
        // Saved from a terminal as the text it shows, cleaned before it is redacted as
        // [`Kept::text`] does.
        let mut screen = (tty && spilling).then(spill::Screen::default);
        let mut capture = capture;
        loop {
            let n = pipe.read(&mut buf).await.unwrap_or(0);
            let text = (capturing || spilling).then(|| match (n, &mut screen) {
                (0, Some(screen)) => redactor.push(&screen.finish()) + &redactor.finish(),
                (0, None) => redactor.finish(),
                (_, Some(screen)) => redactor.push(&screen.push(&buf[..n])),
                (_, None) => redactor.push(&buf[..n]),
            });
            let bytes = match capturing {
                true => text.as_deref().map(str::as_bytes).unwrap_or_default(),
                false => &buf[..n],
            };
            if let Some(file) = &capture
                && let Err(error) = file.write(text.as_deref().unwrap_or_default()).await
            {
                let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .output
                    .push(format!("\nOutput file write failed: {error}\n").as_bytes());
                kill_group(group);
                capture = None;
            }
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            if let (Some(spill), Some(text)) = (&mut shared.spill, &text) {
                spill.push(text.as_bytes());
                if let Some(screen) = &screen {
                    spill.hold(screen.held());
                }
            }
            shared.output.push(bytes);
            queue(&mut shared.pending, bytes);
            shared.recent.extend(bytes);
            if n == 0 {
                shared.open = false;
                drop(shared);
                closed.notify_one();
                return;
            }
            if shared.recent.len() > RECENT {
                let over = shared.recent.len() - RECENT;
                shared.recent.drain(..over);
                shared.recent_cut = true;
            }
        }
    })
}

/// Add `bytes` to `pending`, dropping what comes before its last [`KEEP`] bytes and any
/// piece of a character that the cut left at the front.
fn queue(pending: &mut Vec<u8>, bytes: &[u8]) {
    pending.extend_from_slice(bytes);
    if pending.len() > KEEP {
        let mut cut = pending.len() - KEEP;
        while pending.get(cut).is_some_and(|&b| b & 0xc0 == 0x80) {
            cut += 1;
        }
        pending.drain(..cut);
    }
}

/// Send the complete UTF-8 prefix of `pending`, keeping a split character for later.
fn flush(pending: &mut Vec<u8>, progress: &(dyn Fn(String) + Send + Sync), tty: bool) {
    let end = match std::str::from_utf8(pending) {
        Ok(_) => pending.len(),
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        Err(_) => pending.len(),
    };
    if end == 0 {
        return;
    }
    let rest = pending.split_off(end);
    let text = String::from_utf8_lossy(pending);
    progress(match tty {
        true => plain(&text),
        false => text.into_owned(),
    });
    *pending = rest;
}

/// A new terminal: its master side, then its slave side.
#[allow(unsafe_code)]
fn open_pty() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: TTY_ROWS,
        ws_col: TTY_COLS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `openpty` only writes the two descriptors it opens, which are owned here
    // from then on, and reads the size it is given.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut size,
        )
    };
    if opened != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both were just opened by `openpty` and nothing else owns them.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        use std::os::fd::AsRawFd;
        // SAFETY: setting close-on-exec on a descriptor owned here; the child gets the
        // slave side as its stdio, which is duplicated without the flag.
        unsafe {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    Ok((master, slave))
}

/// Make the child a session leader with its stdin as the controlling terminal, so a
/// ctrl-c typed into it reaches its foreground job. A session leader leads its own
/// process group too, so `kill_group` reaches it as it does a piped command.
#[allow(unsafe_code)]
fn controlling_terminal(command: &mut Command) {
    // SAFETY: `setsid` and `ioctl` are async-signal-safe, which is all a `pre_exec`
    // closure may call.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub(crate) fn kill_group(group: Option<u32>) {
    signal_group(group, libc::SIGKILL);
}

#[allow(unsafe_code)]
fn signal_group(group: Option<u32>, signal: libc::c_int) {
    if let Some(pid) = group.and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: `killpg` only sends a signal; the group is the child's own.
        unsafe {
            libc::killpg(pid, signal);
        }
    }
}

/// A command kept running past its call.
struct Session {
    command: String,
    tty: bool,
    /// What has been typed since the shell last finished a command or took a ctrl-c: an
    /// unfinished line, or lines left inside a quote or heredoc, that the next write
    /// completes and the permission check reads along with it.
    line: String,
    group: Option<u32>,
    used: Instant,
    started: Instant,
    /// The proc's output, read here without waiting on a poll that holds the proc.
    shared: Arc<Mutex<Shared>>,
    proc: Arc<tokio::sync::Mutex<Proc>>,
    /// The agent told when the command exits unpolled; `None` for one nobody is.
    owner: Option<Weak<Exits>>,
}

#[derive(Default)]
struct Sessions {
    next: u32,
    live: BTreeMap<u32, Session>,
}

/// Every session this process has running, whichever agent started it. They outlive the
/// turn, so a dev server keeps serving while the user types; [`kill_all`] ends them.
static SESSIONS: LazyLock<Mutex<Sessions>> = LazyLock::new(Mutex::default);

fn sessions() -> std::sync::MutexGuard<'static, Sessions> {
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keep `proc` as a session, making room by killing the one used least recently. Kept on
/// a task an agent owns, its exit is that agent's to hear about.
fn keep(command: &str, proc: Proc) -> u32 {
    let owner = OWNER
        .try_with(|owner| owner.as_ref().map(Arc::downgrade))
        .ok()
        .flatten();
    let mut sessions = sessions();
    while sessions.live.len() >= MAX_SESSIONS {
        let Some(oldest) = sessions
            .live
            .iter()
            .min_by_key(|(_, s)| s.used)
            .map(|(id, _)| *id)
        else {
            break;
        };
        if let Some(session) = sessions.live.remove(&oldest) {
            kill_group(session.group);
        }
    }
    sessions.next += 1;
    let id = sessions.next;
    sessions.live.insert(
        id,
        Session {
            command: command.to_string(),
            tty: proc.tty,
            line: String::new(),
            group: proc.group,
            used: Instant::now(),
            started: proc.started,
            shared: Arc::clone(&proc.shared),
            proc: Arc::new(tokio::sync::Mutex::new(proc)),
            owner: owner.clone(),
        },
    );
    drop(sessions);
    if let Some(owner) = owner
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        runtime.spawn(watch(id, owner));
    }
    id
}

/// Where one agent's background commands go when they exit with nobody polling them, so
/// it reads each result as a message rather than polling to find out.
pub struct Exits {
    exited: Mutex<Vec<(u32, tokio::time::Instant)>>,
    collected: Mutex<VecDeque<u32>>,
    ready: Notify,
    signal: Arc<super::wait::Signal>,
}

tokio::task_local! {
    /// The agent whose task this is: a session started here reports its exit to it.
    pub static OWNER: Option<Arc<Exits>>;
}

impl Exits {
    pub fn new(signal: Arc<super::wait::Signal>) -> Arc<Self> {
        Arc::new(Self {
            exited: Mutex::default(),
            collected: Mutex::default(),
            ready: Notify::new(),
            signal,
        })
    }

    /// The sessions seen to exit since the last take, in the order they did.
    pub fn take(&self) -> Vec<u32> {
        std::mem::take(&mut *self.exited.lock().unwrap_or_else(|e| e.into_inner()))
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    pub(super) fn collected(&self, id: u32) -> bool {
        self.collected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    pub(super) fn exit_pending(&self, id: u32, deadline: tokio::time::Instant) -> bool {
        self.exited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|&(pending, at)| pending == id && at <= deadline)
    }

    fn remember(&self, id: u32) {
        let mut collected = self.collected.lock().unwrap_or_else(|e| e.into_inner());
        if collected.len() == 2 * MAX_SESSIONS {
            collected.pop_front();
        }
        collected.push_back(id);
    }

    /// Returns once a session has exited and not been taken. Cancel safe: the list is
    /// what it reads, so a wake lost to a dropped future is found on the next call.
    pub async fn exited(&self) {
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self
                .exited
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
            {
                return;
            }
            notified.await;
        }
    }

    fn post(&self, id: u32, command: &str) {
        let command = crate::redact::apply(command.lines().next().unwrap_or_default())
            .chars()
            .take(80)
            .collect::<String>();
        let mut exited = self.exited.lock().unwrap_or_else(|e| e.into_inner());
        exited.push((id, tokio::time::Instant::now()));
        self.signal
            .post(format!("bash session {id} exited: {command}"), true);
        drop(exited);
        self.ready.notify_one();
    }
}

/// How often a session an agent owns is looked at for an exit nobody polled.
const WATCH: Duration = Duration::from_millis(250);

/// Tell `owner` once session `id` exits. A poll that holds the proc is waiting on it, so
/// the session counts as running until that poll lets go; a poll that reads the exit, a
/// stop or an eviction takes it out of the table, which ends the watch.
async fn watch(id: u32, owner: Weak<Exits>) {
    loop {
        tokio::time::sleep(WATCH).await;
        let Some(exits) = owner.upgrade() else {
            return;
        };
        let command = {
            let sessions = sessions();
            let Some(session) = sessions.live.get(&id) else {
                return;
            };
            if !exited(&session.proc) {
                continue;
            }
            session.command.clone()
        };
        exits.post(id, &command);
        return;
    }
}

/// The sessions `exits`'s agent started that are still kept, oldest first.
pub fn owned(exits: &Arc<Exits>) -> Vec<u32> {
    sessions()
        .live
        .iter()
        .filter(|(_, s)| {
            s.owner
                .as_ref()
                .is_some_and(|owner| std::ptr::eq(owner.as_ptr(), Arc::as_ptr(exits)))
        })
        .map(|(&id, _)| id)
        .collect()
}

pub(super) fn owns(exits: &Arc<Exits>, id: u32) -> bool {
    let sessions = sessions();
    sessions.live.get(&id).is_some_and(|session| {
        session
            .owner
            .as_ref()
            .is_some_and(|owner| std::ptr::eq(owner.as_ptr(), Arc::as_ptr(exits)))
    })
}

/// A background command that exited while nobody polled it, with what its poll would
/// have returned.
#[derive(Debug, Clone, PartialEq)]
pub struct Exit {
    pub id: u32,
    /// Known secrets blanked.
    pub command: String,
    pub result: String,
}

/// How long collecting an exited session may drain its output, well past [`DRAIN`].
const REAP: Duration = Duration::from_secs(1);

/// Collect session `id`, which its watch saw exit, as a poll would, and drop it. `None`
/// when a poll, a stop or an eviction got to it first. Run on the owner's task, which
/// knows whether the conversation is private.
pub async fn reap(id: u32) -> Option<Exit> {
    static NEVER: AtomicBool = AtomicBool::new(false);
    let live = Live {
        progress: &|_| {},
        cancel: &NEVER,
        conversation: None,
    };
    let (command, proc, owner) = {
        let sessions = sessions();
        let session = sessions.live.get(&id)?;
        (
            session.command.clone(),
            Arc::clone(&session.proc),
            session.owner.clone(),
        )
    };
    let mut proc = proc.lock().await;
    let waited = match proc.status.is_some() || proc.child.id().is_some_and(zombie) {
        true => proc.wait(tokio::time::Instant::now() + REAP, live).await,
        false => Ok(None),
    };
    let status = match waited {
        Ok(Some(status)) => Ok(status),
        Err(e) => Err(e),
        // Not gone after all: watched again, its output left for the next read.
        Ok(None) => {
            drop(proc);
            if let Some(owner) = owner {
                tokio::spawn(watch(id, owner));
            }
            return None;
        }
    };
    let taken = proc.take();
    sessions().live.remove(&id)?;
    if let Some(owner) = owner.and_then(|owner| owner.upgrade()) {
        owner.remember(id);
    }
    let result = match status {
        Ok(status) => format_output(&taken, status, proc.started.elapsed()),
        Err(e) => format!("Could not wait for session {id}: {e}"),
    };
    Some(Exit {
        id,
        command: crate::redact::apply(&command).into_owned(),
        result,
    })
}

/// The command a session runs and whether it has a terminal, or `None` when there is no
/// such session.
pub(crate) fn session(id: u32) -> Option<(String, bool)> {
    sessions().live.get(&id).map(|s| (s.command.clone(), s.tty))
}

/// A session as the background list shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Running {
    pub id: u32,
    pub command: String,
    pub tty: bool,
    /// Its process group, which is its leader's pid.
    pub group: Option<u32>,
    pub age: Duration,
    /// The command has exited and its result waits for the next poll.
    pub exited: bool,
    /// The last of what it printed, known secrets blanked.
    pub tail: String,
}

/// Every session kept running, oldest first. Nothing is taken from what the next
/// `write_stdin` reads.
pub fn kept() -> Vec<Running> {
    sessions()
        .live
        .iter()
        .map(|(&id, session)| Running {
            id,
            command: session.command.clone(),
            tty: session.tty,
            group: session.group,
            age: session.started.elapsed(),
            exited: exited(&session.proc),
            tail: recent(
                &session.shared.lock().unwrap_or_else(|e| e.into_inner()),
                session.tty,
            ),
        })
        .collect()
}

/// Whether the command has exited. A proc a poll holds is still being waited on, so it
/// counts as running until that poll says otherwise.
fn exited(proc: &tokio::sync::Mutex<Proc>) -> bool {
    let Ok(proc) = proc.try_lock() else {
        return false;
    };
    if proc.captured && proc.lock().open {
        return false;
    }
    proc.status.is_some() || proc.child.id().is_some_and(zombie)
}

/// Whether child `pid` has exited, left unreaped: while it is a zombie its pid, and so
/// the process group id the session kills by, cannot be handed to another process.
#[allow(unsafe_code)]
fn zombie(pid: u32) -> bool {
    // SAFETY: `siginfo_t` is plain data that `waitid` fills, and `WNOWAIT` leaves the
    // child to be reaped by its own `wait`.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        libc::waitid(
            libc::P_PID,
            libc::id_t::from(pid),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == 0
            && info.si_pid() != 0
    }
}

/// The text of `shared.recent`, decoded as a poll would and with known secrets blanked,
/// a value cut at the front included.
fn recent(shared: &Shared, tty: bool) -> String {
    let (front, back) = shared.recent.as_slices();
    let mut bytes = [front, back].concat();
    if shared.recent_cut {
        let start = bytes
            .iter()
            .position(|&b| b & 0xc0 != 0x80)
            .unwrap_or(bytes.len());
        bytes.drain(..start);
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = match tty {
        true => plain(&text),
        false => text.into_owned(),
    };
    match shared.recent_cut {
        true => crate::redact::apply_around_gap("", &text).1,
        false => crate::redact::apply(&text).into_owned(),
    }
}

/// What a shell has been given and not yet run once `chars` follow `line`: a ctrl-c drops
/// what came before it, and a finished command leaves.
pub(crate) fn unrun(line: &str, chars: &str) -> String {
    let typed = format!("{line}{chars}");
    let typed = match typed.rfind('\u{3}') {
        Some(at) => &typed[at + 1..],
        None => &typed,
    };
    let typed = crate::permissions::bash::as_typed(typed);
    typed[crate::permissions::bash::finished(&typed)..].to_string()
}

/// The command session `id` runs, and what typing `chars` into it gives the shell since
/// it last finished a command: what is left of earlier writes, then `chars`.
pub(crate) fn input_line(id: u32, chars: &str) -> Option<(String, String)> {
    let sessions = sessions();
    let session = sessions.live.get(&id)?;
    Some((session.command.clone(), format!("{}{chars}", session.line)))
}

/// What a session is told to do: `\u{3}` interrupts a session without a terminal, and
/// nothing else can be typed into one.
pub(crate) fn check_input(id: u32, chars: &str) -> Result<(String, bool), String> {
    let Some((command, tty)) = session(id) else {
        return Err(format!(
            "no running session {id}. It has exited, or was never started; run the command \
again with `bash`."
        ));
    };
    if !tty && !chars.is_empty() && chars != "\u{3}" {
        return Err(format!(
            "session {id} has no terminal, so only \"\\u0003\" (ctrl-c) can be sent to it. \
Start the command with `tty: true` to type into it."
        ));
    }
    Ok((command, tty))
}

/// Type `chars` into session `id`, then wait up to `wait` for it to exit, with the
/// output it printed since it was last read. An interrupt kills it.
pub(crate) async fn write(id: u32, chars: &str, wait: Duration, live: Live<'_>) -> String {
    let started = Instant::now();
    let proc = {
        let mut sessions = sessions();
        let Some(session) = sessions.live.get_mut(&id) else {
            return format!("no running session {id}.");
        };
        session.used = Instant::now();
        Arc::clone(&session.proc)
    };
    let mut proc = proc.lock().await;
    if !chars.is_empty() {
        let sent = match proc.input.as_mut() {
            Some(input) => match input.write_all(chars.as_bytes()).await {
                Ok(()) => input.flush().await,
                Err(e) => Err(e),
            },
            None if chars == "\u{3}" => {
                signal_group(proc.group, libc::SIGINT);
                Ok(())
            }
            None => Err(io::Error::other("the session has no terminal")),
        };
        if let Err(e) = sent {
            return format!("Could not write to session {id}: {e}");
        }
        if let Some(session) = sessions().live.get_mut(&id) {
            // Only a shell's typing is read as commands.
            session.line = match crate::permissions::bash::is_shell(&session.command) {
                true => unrun(&session.line, chars),
                false => String::new(),
            };
        }
    }
    let waited = proc.wait(tokio::time::Instant::now() + wait, live).await;
    let taken = proc.take();
    match waited {
        Ok(None) => running(id, &taken, started.elapsed()),
        Ok(Some(status)) => {
            sessions().live.remove(&id);
            format_output(&taken, status, started.elapsed())
        }
        Err(e) => {
            sessions().live.remove(&id);
            format!("Could not wait for session {id}: {e}")
        }
    }
}

/// How long a session the user stops has after its ctrl-c before its group is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Stop session `id` for the user: a ctrl-c, then its process group killed if it is still
/// running [`STOP_GRACE`] later. It leaves the table at once, so a poll after it finds no
/// session. False when there is no such session.
pub fn stop(id: u32) -> bool {
    let Some(session) = sessions().live.remove(&id) else {
        return false;
    };
    session
        .shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .stopping = true;
    tokio::spawn(async move {
        let mut proc = session.proc.lock().await;
        if proc.status.is_some() {
            if proc.captured && proc.lock().open {
                kill_group(proc.group);
            }
            return;
        }
        // On a terminal, ctrl-c goes to whatever job has the foreground.
        let typed = match proc.input.as_mut() {
            Some(input) => match input.write_all(b"\x03").await {
                Ok(()) => input.flush().await.is_ok(),
                Err(_) => false,
            },
            None => false,
        };
        if !typed {
            signal_group(proc.group, libc::SIGINT);
        }
        let deadline = Instant::now() + STOP_GRACE;
        while Instant::now() < deadline && !proc.child.id().is_none_or(zombie) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // A non-interactive shell starts its `&` jobs ignoring SIGINT, so they outlive a
        // leader the ctrl-c ended. Unreaped, the leader keeps the group id from reuse.
        kill_group(proc.group);
        if let Ok(status) = proc.child.wait().await {
            proc.status = Some(status);
        }
    });
    true
}

/// Close and remove the output files of the sessions conversation `session` and its
/// children keep, when it turns private: their later results stay inline.
pub fn close_spills(session: &str) {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let own = crate::sessions::state_dir(&cwd, session);
    // A child's conversation id, and so its state directory, is the session's and a suffix.
    let child = format!("{session}-");
    let owned = |dir: &std::path::Path| {
        let Some(state) = dir.parent().and_then(std::path::Path::parent) else {
            return false;
        };
        state.parent() == own.parent()
            && state.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name == session || name.starts_with(&child)
            })
    };
    for live in sessions().live.values() {
        let mut shared = live.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(spill) = &mut shared.spill
            && owned(spill.dir())
        {
            spill.close();
        }
    }
}

/// Kill every session, when bhai exits: a session's process group is its own, so
/// nothing else would end a dev server left running.
pub fn kill_all() {
    for (_, session) in std::mem::take(&mut sessions().live) {
        kill_group(session.group);
    }
}

/// [`kill_all`] for a panic hook: a panic raised while this thread holds the sessions
/// would wait forever on its own lock, so after a short wait it gives up instead.
pub fn kill_all_panicking() {
    let begun = Instant::now();
    let mut sessions = loop {
        match SESSIONS.try_lock() {
            Ok(sessions) => break sessions,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) if begun.elapsed() < PANIC_WAIT => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::sync::TryLockError::WouldBlock) => return,
        }
    };
    for (_, session) in std::mem::take(&mut sessions.live) {
        kill_group(session.group);
    }
}

/// How long [`kill_all_panicking`] waits for another thread to let go of the sessions.
const PANIC_WAIT: Duration = Duration::from_millis(100);

/// Make a hangup, an interrupt or a terminate end every session before bhai dies of it,
/// as it still does: the sessions' process groups would outlive it, holding their ports.
/// The session's worktrees are settled after, as quitting settles them. A signal a
/// running session took with `shutdown::take` goes to it instead, the first time.
pub fn kill_all_on_signal() -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    for kind in [
        SignalKind::hangup(),
        SignalKind::interrupt(),
        SignalKind::terminate(),
    ] {
        let mut stream = signal(kind)?;
        tokio::spawn(async move {
            while stream.recv().await.is_some() {
                if crate::shutdown::hand_over(kind.as_raw_value()) {
                    continue;
                }
                kill_all();
                super::browser::kill_all();
                #[cfg(feature = "dictation")]
                crate::dictation::kill_all();
                crate::worktrees::settle();
                crate::peers::withdraw(true);
                die_of(kind.as_raw_value());
            }
        });
    }
    Ok(())
}

/// End this process with `signal`, as if no handler had caught it.
#[allow(unsafe_code)]
fn die_of(signal: libc::c_int) {
    // SAFETY: restoring the default action and raising a signal touch no memory.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// What [`Proc::take`] took: the output's kept ends, and when the whole was too long to
/// show and is saved, where.
struct Taken {
    output: Kept,
    saved: Option<spill::Portion>,
}

/// What the command printed: a summary of the saved output when there is one, otherwise
/// the output trimmed to [`super::MAX_OUTPUT`].
fn body(taken: &Taken) -> String {
    match &taken.saved {
        Some(saved) => saved.render(),
        None => truncate(&inline(&taken.output)),
    }
}

/// What the command printed, or a note that it printed nothing.
fn inline(output: &Kept) -> String {
    let mut body = output.text();
    if body.trim().is_empty() {
        body.push_str("(no output)");
    }
    body
}

/// The result the model sees: exit status, then the output, then the trailer.
fn format_output(taken: &Taken, status: ExitStatus, took: Duration) -> String {
    let code = status
        .code()
        .map_or_else(|| KILLED.to_string(), |c| c.to_string());
    format!("{EXIT}{code}\n{}{}", body(taken), trailer(taken, took))
}

/// The result for a command still running: its session, then what it printed since it
/// was last read.
fn running(id: u32, taken: &Taken, took: Duration) -> String {
    format!("{RUNNING}{id}\n{}{}", body(taken), trailer(taken, took))
}

/// Last, so [`outcome`], which reads the first line, is unaffected.
fn trailer(taken: &Taken, took: Duration) -> String {
    let lines = taken.output.lines();
    let s = if lines == 1 { "" } else { "s" };
    format!(
        "\n{TRAILER}{lines} line{s}, {:.1}s] [local time: {}]",
        took.as_secs_f64(),
        super::local_time(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;

    static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);

    #[test]
    fn the_result_says_how_the_command_ended() {
        assert_eq!(outcome("exit code: 0\nok"), Some(Outcome::Succeeded));
        assert_eq!(outcome("exit code: 128\n"), Some(Outcome::Failed(128)));
        assert_eq!(
            outcome("exit code: killed by signal\n"),
            Some(Outcome::Killed)
        );
        assert_eq!(
            outcome("Command timed out after 120s and was killed."),
            Some(Outcome::TimedOut)
        );
        assert_eq!(
            outcome("Could not start the command: no such file"),
            Some(Outcome::Unstarted)
        );
        assert_eq!(
            outcome("The user rejected this call; it did not run."),
            None
        );
    }

    fn quiet() -> Live<'static> {
        Live {
            progress: &|_| {},
            cancel: &NOT_CANCELLED,
            conversation: None,
        }
    }

    #[tokio::test]
    async fn typed_output_is_saved_in_full_with_a_bounded_result() {
        use std::os::unix::fs::PermissionsExt;
        let path = super::super::temp_dir().join("output.log");
        let session = uuid::Uuid::new_v4().to_string();
        let typed = Typed::start("seq 1 50000", &session, &path).unwrap();
        let (background, request) = tokio::sync::oneshot::channel();
        let result = typed.wait(request).await;
        drop(background);
        assert!(result.starts_with("exit code: 0"), "{result}");
        assert!(result.len() < super::super::MAX_OUTPUT + 1024);
        let output = std::fs::read_to_string(&path).unwrap();
        assert_eq!(output.lines().count(), 50000);
        assert!(output.contains("\n25000\n"));
        assert!(output.ends_with("50000\n"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn typed_output_redacts_split_secrets_in_both_streams() {
        let path = super::super::temp_dir().join("output.log");
        crate::redact::register("typed-output-test-credential");
        let session = uuid::Uuid::new_v4().to_string();
        let typed = Typed::start("printf typed-output-test-; sleep 0.05; printf credential; printf typed-output-test-credential >&2", &session, &path).unwrap();
        let (background, request) = tokio::sync::oneshot::channel();
        let result = typed.wait(request).await;
        drop(background);
        let output = std::fs::read_to_string(&path).unwrap();
        assert_eq!(output, "[REDACTED][REDACTED]");
        assert!(!result.contains("typed-output-test-credential"));
    }

    #[tokio::test]
    async fn typed_output_keeps_draining_after_the_shell_itself_exits() {
        let path = super::super::temp_dir().join("output.log");
        let session = uuid::Uuid::new_v4().to_string();
        let typed = Typed::start(
            "printf before; (sleep 0.3; printf after) &",
            &session,
            &path,
        )
        .unwrap();
        let (background, request) = tokio::sync::oneshot::channel();
        let result = typed.wait(request).await;
        drop(background);
        assert!(result.starts_with("exit code: 0"), "{result}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "beforeafter");
    }

    #[tokio::test]
    async fn typed_backgrounding_keeps_the_output_file_live() {
        let path = super::super::temp_dir().join("output.log");
        let session = uuid::Uuid::new_v4().to_string();
        let typed =
            Typed::start("printf before; sleep 0.3; printf after", &session, &path).unwrap();
        let id = typed.id;
        let (background, request) = tokio::sync::oneshot::channel();
        background.send(()).unwrap();
        let result = typed.wait(request).await;
        assert_eq!(session_id(&result), id);
        assert!(kept().iter().any(|s| s.id == id));
        let result = write(id, "", Duration::from_secs(5), quiet()).await;
        assert!(result.starts_with("exit code: 0"), "{result}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "beforeafter");
        assert!(super::session(id).is_none());
    }

    #[tokio::test]
    async fn shell_scratch_space_is_owned_by_its_session() {
        let cwd = std::env::current_dir().unwrap();
        let first = uuid::Uuid::new_v4().to_string();
        let second = uuid::Uuid::new_v4().to_string();
        for id in [&first, &second] {
            let conversation = super::super::Conversation {
                id,
                model: "test",
                history: &[],
                ..Default::default()
            };
            let live = Live {
                conversation: Some(conversation),
                ..quiet()
            };
            let command = "printf '%s\\n' \"$BHAI_SESSION_DIR\" \"$BHAI_SCRATCH_DIR\" \"$TMPDIR\"; printf '%s' \"$BHAI_SESSION_DIR\" > \"$TMPDIR/work\"";
            let result = run_in(command, None, None, live).await;
            assert_eq!(outcome(&result), Some(Outcome::Succeeded), "{result}");
            let state = crate::sessions::state_dir(&cwd, id);
            let scratch = crate::sessions::scratch_dir(&cwd, id);
            assert!(
                result.contains(&format!(
                    "{}\n{}\n{}",
                    state.display(),
                    scratch.display(),
                    scratch.display()
                )),
                "{result}"
            );
            assert_eq!(
                std::fs::read_to_string(scratch.join("work")).unwrap(),
                state.display().to_string()
            );
        }
        for id in [&first, &second] {
            let state = crate::sessions::state_dir(&cwd, id);
            assert_eq!(
                std::fs::read_to_string(state.join("scratch/work")).unwrap(),
                state.display().to_string()
            );
            std::fs::remove_dir_all(state).unwrap();
        }
    }

    /// Run `command` in a session of its own, returning the result and the session's
    /// output directory, which the caller removes.
    async fn in_session(command: &str, wait: Duration) -> (String, std::path::PathBuf) {
        let id = uuid::Uuid::new_v4().to_string();
        let conversation = super::super::Conversation {
            id: &id,
            model: "test",
            history: &[],
            ..Default::default()
        };
        let live = Live {
            conversation: Some(conversation),
            ..quiet()
        };
        let result = start(command, None, wait, false, live).await;
        let cwd = std::env::current_dir().unwrap();
        (
            result,
            crate::sessions::scratch_dir(&cwd, &id).join(spill::OUTPUT),
        )
    }

    fn saved_path(result: &str) -> std::path::PathBuf {
        let at = result.find("is saved in ").unwrap() + "is saved in ".len();
        let rest = &result[at..];
        let end = rest.find(".log").unwrap() + ".log".len();
        std::path::PathBuf::from(&rest[..end])
    }

    #[tokio::test]
    async fn short_output_in_a_session_is_shown_whole_and_not_saved() {
        let (result, dir) = in_session("seq 1 500", YIELD).await;
        let (body, _) = result.rsplit_once('\n').unwrap();
        let expected: String = (1..=500).map(|n| format!("\n{n}")).collect();
        assert_eq!(body, format!("exit code: 0{expected}\n"));
        assert!(!dir.exists());
        std::fs::remove_dir_all(dir.ancestors().nth(2).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn long_output_is_saved_whole_and_its_failures_surface() {
        let command = "for i in $(seq 1 3000); do \
            if [ $i = 1234 ]; then echo \"error: thing $i broke\"; \
            else echo \"line $i of a long build log\"; fi; done; exit 1";
        let (result, dir) = in_session(command, YIELD).await;
        assert_eq!(outcome(&result), Some(Outcome::Failed(1)), "{result}");
        let path = saved_path(&result);
        assert!(path.starts_with(&dir), "{result}");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved.lines().count(), 3000);
        assert_eq!(saved.lines().nth(1233), Some("error: thing 1234 broke"));
        assert!(
            result.contains(&format!(
                "The output was {} bytes over 3000 lines",
                saved.len()
            )),
            "{result}"
        );
        assert!(
            result.contains("look like failures, outside those shown below, 1 of 1:\n1234: error: thing 1234 broke\n"),
            "{result}"
        );
        assert!(result.contains("\nFirst lines:\n1: line 1 of"), "{result}");
        assert!(
            result.contains("\n3000: line 3000 of a long build log\n[output: 3000 lines, "),
            "{result}"
        );
        assert!(result.len() < 4096, "{}", result.len());
        std::fs::remove_dir_all(dir.ancestors().nth(2).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn a_polled_session_summarises_each_long_stretch() {
        let command = "seq 1 2000; sleep 0.5; seq 2001 4000";
        let (result, dir) = in_session(command, Duration::from_millis(300)).await;
        let id = session_id(&result);
        let path = saved_path(&result);
        assert!(result.contains("over 2000 lines"), "{result}");
        let result = write(id, "", Duration::from_secs(5), quiet()).await;
        assert_eq!(outcome(&result), Some(Outcome::Succeeded), "{result}");
        assert_eq!(saved_path(&result), path);
        assert!(result.contains(" as lines 2001 to 4000; "), "{result}");
        assert!(result.contains("\nFirst lines:\n2001: 2001\n"), "{result}");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved.lines().count(), 4000);
        std::fs::remove_dir_all(dir.ancestors().nth(2).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn private_mode_keeps_long_output_inline_and_saves_nothing() {
        let privacy = Arc::new(crate::privacy::Privacy::default());
        privacy.begin();
        let (result, dir) = crate::privacy::CURRENT
            .scope(std::cell::RefCell::new(privacy), async {
                in_session("seq 1 10000", YIELD).await
            })
            .await;
        assert!(result.contains("bytes trimmed"), "{result}");
        assert!(!result.contains("is saved in"), "{result}");
        assert!(!dir.exists());
        std::fs::remove_dir_all(dir.ancestors().nth(2).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn long_terminal_output_is_saved_as_the_text_it_shows() {
        let id = uuid::Uuid::new_v4().to_string();
        let live = Live {
            conversation: Some(super::super::Conversation {
                id: &id,
                model: "test",
                history: &[],
                ..Default::default()
            }),
            ..quiet()
        };
        let command =
            "for i in $(seq 1 1000); do printf '\\033[1mbold %s\\033[0m\\rline %s\\n' $i $i; done";
        let result = start(command, None, YIELD, true, live).await;
        assert_eq!(outcome(&result), Some(Outcome::Succeeded), "{result}");
        let saved = std::fs::read_to_string(saved_path(&result)).unwrap();
        assert_eq!(saved.lines().count(), 1000, "{saved}");
        assert_eq!(saved.lines().nth(499), Some("line 500"));
        assert!(!saved.contains('\u{1b}') && !saved.contains('\r'));
        assert!(result.contains("\n1000: line 1000\n"), "{result}");
        let cwd = std::env::current_dir().unwrap();
        std::fs::remove_dir_all(crate::sessions::state_dir(&cwd, &id)).unwrap();
    }

    #[tokio::test]
    async fn a_prompt_after_long_terminal_output_is_shown() {
        let id = uuid::Uuid::new_v4().to_string();
        let live = Live {
            conversation: Some(super::super::Conversation {
                id: &id,
                model: "test",
                history: &[],
                ..Default::default()
            }),
            ..quiet()
        };
        let command = "seq 1 2000; printf 'Password: '; read x; echo got $x";
        let result = start(command, None, Duration::from_millis(500), true, live).await;
        // Answered before anything is checked, so a failure does not leave it waiting.
        let answer = write(session_id(&result), "y\n", Duration::from_secs(5), quiet()).await;
        assert_eq!(outcome(&answer), Some(Outcome::Succeeded), "{answer}");
        assert!(saved_path(&result).exists(), "{result}");
        assert!(result.contains("\n2001: Password: \n"), "{result}");
        let cwd = std::env::current_dir().unwrap();
        std::fs::remove_dir_all(crate::sessions::state_dir(&cwd, &id)).unwrap();
    }

    #[tokio::test]
    async fn turning_private_closes_a_kept_sessions_file_at_once() {
        let command = "seq 1 2000; sleep 30";
        let (result, dir) = in_session(command, Duration::from_millis(300)).await;
        let id = session_id(&result);
        // The file is found once `seq` has filled it, not read from the first answer:
        // a loaded machine may not have run `seq` within the 300ms that answer waits.
        let path = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let full = std::fs::read_dir(&dir).ok().and_then(|entries| {
                    entries.flatten().map(|e| e.path()).find(|path| {
                        std::fs::read_to_string(path).is_ok_and(|t| t.lines().count() == 2000)
                    })
                });
                if let Some(path) = full {
                    return path;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("seq never filled a saved file");
        let state = dir.ancestors().nth(2).unwrap();
        let session = state.file_name().unwrap().to_string_lossy().into_owned();
        // Another conversation's file stays.
        close_spills(&uuid::Uuid::new_v4().to_string());
        assert!(path.exists());
        close_spills(&session);
        assert!(!path.exists());
        let result = write(id, "\u{3}", Duration::from_secs(5), quiet()).await;
        assert!(!result.contains("is saved in"), "{result}");
        std::fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn parses_a_well_formed_call() {
        let args = json!({"command": "ls -la"});
        assert_eq!(parse_command(&args).unwrap(), "ls -la");
    }

    #[tokio::test]
    async fn a_workdir_is_where_the_command_runs_and_shows_in_the_summary() {
        let dir = std::env::temp_dir().join(format!("bhai-workdir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.canonicalize().unwrap();
        let args = json!({"command": "pwd", "workdir": path.to_str().unwrap()});
        assert_eq!(
            Bash.describe(&args).unwrap(),
            format!("pwd  (in {})", path.display())
        );
        let (out, ran) = Bash.execute(&args).await;
        assert!(ran && out.contains(path.to_str().unwrap()), "{out}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_workdir_must_be_a_directory() {
        assert_eq!(parse_workdir(&json!({"command": "ls"})), Ok(None));
        assert_eq!(parse_workdir(&json!({"workdir": ""})), Ok(None));
        assert!(parse_workdir(&json!({"workdir": 1})).is_err());
        let args = json!({"command": "ls", "workdir": "/no/such/dir/bhai"});
        assert!(
            Bash.describe(&args)
                .unwrap_err()
                .contains("not a directory")
        );
    }

    #[test]
    fn rejects_a_missing_or_empty_command() {
        assert!(parse_command(&json!({})).is_err());
        assert!(parse_command(&json!({"command": "  "})).is_err());
        assert!(parse_command(&json!({"command": 1})).is_err());
    }

    #[tokio::test]
    async fn runs_a_command_and_reports_the_exit_code() {
        let out = run("echo hi; exit 3", None, quiet()).await;
        assert!(out.starts_with("exit code: 3"), "{out}");
        assert!(out.contains("hi"), "{out}");
    }

    /// Runs itself as a child with credential-named variables set, since a test cannot
    /// set the environment of its own process.
    #[tokio::test]
    async fn credential_variables_do_not_reach_the_command() {
        const NAME: &str = "tools::bash::tests::credential_variables_do_not_reach_the_command";
        if std::env::var_os("BHAI_TEST_CHILD").is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("BHAI_TEST_CHILD", "1")
                .env("BHAI_TEST_API_TOKEN", "withheld-value")
                .env("BHAI_TEST_PLAIN", "kept-value")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        crate::childenv::set_pass(&[]);
        let out = run("env", None, quiet()).await;
        assert!(out.contains("BHAI_TEST_PLAIN=kept-value"), "{out}");
        assert!(!out.contains("BHAI_TEST_API_TOKEN"), "{out}");
        assert!(!out.contains("withheld-value"), "{out}");
    }

    #[tokio::test]
    async fn the_command_runs_with_a_fixed_non_interactive_environment() {
        let out = run(
            "echo \"$TERM $NO_COLOR $PAGER $GIT_PAGER $GIT_TERMINAL_PROMPT\"",
            None,
            quiet(),
        )
        .await;
        assert!(out.contains("dumb 1 cat cat 0"), "{out}");
        let out = run("echo \"$LANG $LC_ALL\"", None, quiet()).await;
        assert!(out.contains("UTF-8"), "{out}");
    }

    /// Runs itself as a child, since the configured environment is set once per process.
    #[tokio::test]
    async fn the_configured_environment_reaches_the_command_and_the_project_needs_trust() {
        const NAME: &str = "tools::bash::tests::the_configured_environment_reaches_the_command_and_the_project_needs_trust";
        if std::env::var_os("BHAI_TEST_CHILD").is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("BHAI_TEST_CHILD", "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        use crate::childenv::{Extra, Project};
        let dir = std::env::temp_dir().join(format!("bhai-bashenv-{}", uuid::Uuid::new_v4()));
        let (home, repo) = (dir.join("home"), dir.join("repo"));
        let tool = |bin: &std::path::Path, says: &str| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(bin).unwrap();
            let path = bin.join("bhai-test-tool");
            std::fs::write(&path, format!("#!/bin/sh\necho {says}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        tool(&home.join("tools"), "user-tool");
        tool(&repo.join("tools"), "project-tool");
        let file = repo.join(crate::config::PROJECT);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let project = |level: &str| {
            format!(
                "[bash]\npath = [{:?}]\n[bash.env]\nT_LEVEL = {level:?}\n",
                repo.join("tools").display().to_string()
            )
        };
        std::fs::write(&file, project("project")).unwrap();
        let trust = crate::permissions::Trust::new(&home.join(".config/bhai"), &repo);
        crate::childenv::set_configured(
            Extra {
                env: [("T_A", "a"), ("T_LEVEL", "user")]
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .into(),
                path: vec!["~/tools".to_string()],
            },
            Some(&home),
            Project {
                file: file.clone(),
                parse: Box::new(|bytes| crate::config::project_bash(bytes, &[])),
                trusted: Box::new({
                    let trust = trust.clone();
                    move || {
                        let snapshot = trust.snapshot();
                        trust.matches(&snapshot).then_some(())?;
                        Some(snapshot.config()?.to_vec())
                    }
                }),
            },
        );
        let command = "bhai-test-tool; echo \"$T_A $T_LEVEL $TERM\"";
        let out = run(command, None, quiet()).await;
        assert!(out.contains("user-tool\na user dumb"), "{out}");
        trust.trust().unwrap();
        let out = run(command, None, quiet()).await;
        assert!(out.contains("project-tool\na project dumb"), "{out}");
        // An edit needs trust again, then applies without a restart.
        std::fs::write(&file, project("edited")).unwrap();
        let out = run(command, None, quiet()).await;
        assert!(out.contains("user-tool\na user dumb"), "{out}");
        trust.trust().unwrap();
        let out = run(command, None, quiet()).await;
        assert!(out.contains("project-tool\na edited dumb"), "{out}");
        trust.untrust().unwrap();
        let out = run(command, None, quiet()).await;
        assert!(out.contains("user-tool\na user dumb"), "{out}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn registered_secrets_are_redacted_from_stdout_and_stderr() {
        crate::redact::register("bash-test-secret-value");
        let out = run(
            "echo out bash-test-secret-value; echo err bash-test-secret-value >&2",
            None,
            quiet(),
        )
        .await;
        assert!(out.contains("out [REDACTED]"), "{out}");
        assert!(out.contains("err [REDACTED]"), "{out}");
        assert!(!out.contains("bash-test-secret-value"), "{out}");
    }

    /// `None` when this kernel has no Landlock to test with.
    async fn sandboxed(command: &str, sandbox: &Sandbox) -> Option<String> {
        let out = run_in(command, None, Some(sandbox), quiet()).await;
        if cfg!(target_os = "linux") && out.starts_with(UNSTARTED) && out.contains("Landlock") {
            return None;
        }
        Some(out)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn a_sandboxed_command_writes_only_under_its_writable_dirs() {
        let (inside, outside) = (crate::tools::temp_dir(), crate::tools::temp_dir());
        let sandbox = Sandbox::with(vec![inside.clone(), "/dev".into()], true);
        let command = format!(
            "echo a > {0}/a; mkdir {0}/d; echo b > {1}/b; mkdir {1}/d; \
             echo c > /dev/null && echo done",
            inside.display(),
            outside.display(),
        );
        let Some(out) = sandboxed(&command, &sandbox).await else {
            return;
        };
        assert!(out.contains("done"), "{out}");
        let denied = if cfg!(target_os = "macos") {
            "Operation not permitted"
        } else {
            "Permission denied"
        };
        assert!(out.contains(denied), "{out}");
        assert!(
            inside.join("a").exists() && inside.join("d").is_dir(),
            "{out}"
        );
        assert!(!outside.join("b").exists(), "{out}");
        assert!(!outside.join("d").exists(), "{out}");
        // Reads are not confined.
        std::fs::write(outside.join("r"), "readable").unwrap();
        let read = format!("cat {}/r", outside.display());
        let out = sandboxed(&read, &sandbox).await.unwrap();
        assert!(out.starts_with("exit code: 0\nreadable"), "{out}");
        let _ = std::fs::remove_dir_all(inside);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn a_sandbox_without_network_refuses_a_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let command = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected");
        let open = Sandbox::with(vec!["/dev".into()], true);
        let Some(out) = sandboxed(&command, &open).await else {
            return;
        };
        assert!(out.contains("connected"), "{out}");
        let Some(out) = sandboxed(&command, &Sandbox::with(vec!["/dev".into()], false)).await
        else {
            return;
        };
        assert!(!out.contains("connected"), "{out}");
        assert!(!out.starts_with("exit code: 0"), "{out}");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn a_sandbox_through_a_proxy_connects_to_its_port_alone() {
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = |listener: &std::net::TcpListener| listener.local_addr().unwrap().port();
        let command = |port: u16| format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected");
        let sandbox = Sandbox::with(vec!["/dev".into()], true).through(Some(port(&proxy)));
        let Some(out) = sandboxed(&command(port(&proxy)), &sandbox).await else {
            return;
        };
        assert!(out.contains("connected"), "{out}");
        let out = sandboxed(&command(port(&other)), &sandbox).await.unwrap();
        assert!(!out.contains("connected"), "{out}");
    }

    #[tokio::test]
    async fn merges_stderr_into_the_output() {
        let out = run("echo oops >&2", None, quiet()).await;
        assert!(out.contains("oops"), "{out}");
    }

    #[tokio::test]
    async fn stdout_and_stderr_keep_the_order_they_were_written_in() {
        let out = run("echo 1; echo 2 >&2; echo 3; echo 4 >&2", None, quiet()).await;
        assert!(out.starts_with("exit code: 0\n1\n2\n3\n4\n"), "{out}");
    }

    #[tokio::test]
    async fn output_streams_before_exit_and_the_result_is_unchanged() {
        let command = "printf 'a\\n'; sleep 0.3; printf 'b\\n'; printf 'e' >&2";
        let start = Instant::now();
        let chunks = Mutex::new(Vec::new());
        let progress = |chunk: String| chunks.lock().unwrap().push((start.elapsed(), chunk));
        let cancel = AtomicBool::new(false);
        let live = Live {
            progress: &progress,
            cancel: &cancel,
            conversation: None,
        };
        let out = run(command, None, live).await;
        let total = start.elapsed();

        let chunks = chunks.into_inner().unwrap();
        let (first_at, first) = &chunks[0];
        assert_eq!(first, "a\n");
        assert!(
            total - *first_at >= Duration::from_millis(200),
            "{chunks:?}"
        );
        let joined = chunks.iter().map(|(_, c)| c.as_str()).collect::<String>();
        assert_eq!(joined, "a\nb\ne");

        let plain = std::process::Command::new("bash")
            .arg("-lc")
            .arg(format!("{{ {command}; }} 2>&1"))
            .output()
            .unwrap();
        let mut output = Kept::default();
        output.push(&plain.stdout);
        let (body, trailer) = out.rsplit_once('\n').unwrap();
        assert!(trailer.starts_with("[output: 3 lines, "), "{out}");
        let taken = Taken {
            output,
            saved: None,
        };
        let plain = format_output(&taken, plain.status, Duration::ZERO);
        assert_eq!(body, plain.rsplit_once('\n').unwrap().0);
        assert_eq!(body, "exit code: 0\na\nb\ne");
    }

    #[tokio::test]
    async fn an_interrupt_kills_the_whole_group() {
        let dir = crate::tools::temp_dir();
        let marker = dir.join("late");
        let command = format!(
            "printf 'a\\n'; (sleep 1; touch {}) & sleep 5",
            marker.display()
        );
        let cancel = AtomicBool::new(false);
        let progress = |_: String| cancel.store(true, Ordering::Relaxed);
        let live = Live {
            progress: &progress,
            cancel: &cancel,
            conversation: None,
        };
        let start = Instant::now();
        let out = run(&command, None, live).await;
        assert!(start.elapsed() < Duration::from_secs(1), "{out}");
        assert!(
            out.starts_with("exit code: killed by signal\na\n\n[output: 1 line, "),
            "{out}"
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !marker.exists(),
            "the background job outlived the interrupt"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A backgrounded job inherits the pipe, so waiting for the end of file waits for
    /// that job. The command's own exit is what ends the read.
    #[tokio::test]
    async fn a_backgrounded_job_does_not_hold_the_command_open() {
        let start = Instant::now();
        let out = run(
            "printf 'quick\\n'; (sleep 3; printf 'late\\n') &",
            None,
            quiet(),
        )
        .await;
        assert!(start.elapsed() < Duration::from_secs(2), "{out}");
        assert!(out.starts_with("exit code: 0\nquick\n"), "{out}");
    }

    #[test]
    fn output_past_the_cap_keeps_both_ends_and_counts_the_middle() {
        let mut kept = Kept::default();
        // In chunks, as the pipe delivers it.
        for _ in 0..(KEEP * 3 / 100) {
            kept.push(&b"x".repeat(100));
        }
        kept.push(b"tail");
        let out = kept.text();
        assert!(out.len() < KEEP * 3, "{}", out.len());
        assert!(out.ends_with("tail"), "the last bytes are kept");
        assert!(kept.dropped > 0);
        assert!(out.contains(&format!("{} bytes trimmed", kept.dropped)));
        // Under the cap nothing is touched.
        let mut small = Kept::default();
        small.push(b"a\nb\n");
        assert_eq!(small.text(), "a\nb\n");
    }

    #[test]
    fn a_secret_cut_by_the_gap_leaves_no_piece_behind() {
        crate::redact::register("bash-test-gap-secret-e41c");
        let mut kept = Kept::default();
        kept.push(&b"x".repeat(KEEP - 9));
        kept.push(b"bash-test-gap-secret-e41c");
        kept.push(&b"y".repeat(KEEP - 11));
        assert!(kept.dropped > 0);
        let out = kept.text();
        assert!(
            out.contains("x[REDACTED]\n\n[..."),
            "{}",
            &out[KEEP - 20..KEEP + 40]
        );
        assert!(
            out.contains("...]\n\n[REDACTED]y"),
            "{}",
            &out[out.len() - KEEP - 40..]
        );
        assert!(!out.contains("bash-test") && !out.contains("e41c"));
    }

    #[tokio::test]
    async fn the_result_ends_with_the_line_count_and_wall_time() {
        let out = run("seq 1 5", None, quiet()).await;
        assert!(out.starts_with("exit code: 0\n1\n2\n3\n4\n5\n"), "{out}");
        let last = out.lines().last().unwrap();
        assert!(
            last.starts_with("[output: 5 lines, ")
                && last.contains("s] [local time: ")
                && last.ends_with(']'),
            "{last}"
        );
        assert_eq!(outcome(&out), Some(Outcome::Succeeded));

        let out = run("sleep 0.3", None, quiet()).await;
        assert!(out.contains("(no output)\n[output: 0 lines, "), "{out}");
        let took = out
            .lines()
            .last()
            .unwrap()
            .strip_prefix("[output: 0 lines, ")
            .unwrap()
            .split_once("s] [local time: ")
            .unwrap()
            .0
            .parse::<f64>()
            .unwrap();
        assert!(took >= 0.3, "{out}");
        assert!(
            trailer(
                &Taken {
                    output: Kept::default(),
                    saved: None,
                },
                Duration::from_millis(300)
            )
            .starts_with("\n[output: 0 lines, 0.3s] [local time: ")
        );

        // A last line without its newline counts, and so does stderr.
        let out = run("printf 'a\\n'; echo e >&2; printf b; exit 2", None, quiet()).await;
        assert!(
            out.starts_with("exit code: 2\na\ne\nb\n[output: 3 lines, "),
            "{out}"
        );
        assert_eq!(outcome(&out), Some(Outcome::Failed(2)));
    }

    fn session_id(out: &str) -> u32 {
        match outcome(out) {
            Some(Outcome::Running(id)) => id,
            other => panic!("{other:?}: {out}"),
        }
    }

    #[tokio::test]
    async fn a_command_still_running_yields_a_session_that_a_poll_finishes() {
        let wait = Duration::from_millis(300);
        let command = "printf 'a\\n'; sleep 1; printf 'b\\n'; exit 4";
        let out = start(command, None, wait, false, quiet()).await;
        let id = session_id(&out);
        assert!(out.starts_with(&format!("{RUNNING}{id}\na\n")), "{out}");
        assert!(out.contains("[output: 1 line, "), "{out}");
        assert_eq!(session(id), Some((command.to_string(), false)));

        let out = write(id, "", Duration::from_secs(5), quiet()).await;
        // Only what it printed since the last read.
        assert!(out.starts_with("exit code: 4\nb\n"), "{out}");
        assert_eq!(outcome(&out), Some(Outcome::Failed(4)));
        assert_eq!(session(id), None);
        assert!(check_input(id, "").is_err());
    }

    /// The background list reads a session's output without taking it from the poll.
    #[tokio::test]
    async fn the_kept_list_shows_a_tail_and_leaves_the_output_to_the_poll() {
        crate::redact::register("bash-kept-secret-55e1");
        let command = "printf 'a bash-kept-secret-55e1\\n'; sleep 0.5; printf 'later\\n'; sleep 30";
        let out = start(command, None, YIELD_MIN, false, quiet()).await;
        assert!(!out.contains("later"), "{out}");
        let id = session_id(&out);
        let row = kept().into_iter().find(|r| r.id == id).unwrap();
        assert_eq!(
            (row.command.as_str(), row.tty, row.exited),
            (command, false, false)
        );
        assert!(row.group.is_some());
        assert_eq!(row.tail, "a [REDACTED]\n");
        let begun = Instant::now();
        while !kept()
            .iter()
            .any(|r| r.id == id && r.tail.ends_with("later\n"))
        {
            assert!(begun.elapsed() < Duration::from_secs(5), "never printed");
            tokio::time::sleep(TICK).await;
        }
        let tail = kept().into_iter().find(|r| r.id == id).unwrap().tail;
        assert_eq!(tail, "a [REDACTED]\nlater\n");
        // Listing it consumed nothing: the poll still reads what was printed after the
        // start yielded.
        let out = write(id, "", YIELD_MIN, quiet()).await;
        assert!(matches!(outcome(&out), Some(Outcome::Running(_))), "{out}");
        assert!(out.contains("later\n"), "{out}");
        let out = write(id, "\u{3}", Duration::from_secs(5), quiet()).await;
        assert!(!matches!(outcome(&out), Some(Outcome::Running(_))), "{out}");
        assert!(kept().iter().all(|r| r.id != id));
    }

    #[tokio::test]
    async fn an_exited_session_shows_as_exited_until_its_poll_reads_it() {
        let out = start("sleep 0.5; echo done", None, YIELD_MIN, false, quiet()).await;
        let id = session_id(&out);
        let begun = Instant::now();
        while !kept().iter().any(|r| r.id == id && r.exited) {
            assert!(begun.elapsed() < Duration::from_secs(5), "never exited");
            tokio::time::sleep(TICK).await;
        }
        // Listing it leaves it unreaped, so its group id cannot go to another process
        // while the session still holds it.
        let group = kept().into_iter().find(|r| r.id == id).unwrap().group;
        assert!(
            zombie(group.unwrap()),
            "the leader was reaped by the listing"
        );
        let out = write(id, "", Duration::from_secs(5), quiet()).await;
        assert!(out.starts_with("exit code: 0\ndone\n"), "{out}");
        assert_eq!(session(id), None);
    }

    /// Whether nothing of group `group` is left running.
    #[allow(unsafe_code)]
    fn ended(group: u32) -> bool {
        // SAFETY: signal 0 only checks that the group exists.
        zombie(group) || unsafe { libc::killpg(group as i32, 0) } != 0
    }

    async fn stopped_within(group: u32, limit: Duration) {
        let begun = Instant::now();
        while !ended(group) {
            assert!(begun.elapsed() < limit, "the group outlived {limit:?}");
            tokio::time::sleep(TICK).await;
        }
    }

    #[tokio::test]
    async fn a_stopped_session_takes_its_ctrl_c_and_leaves_the_table() {
        let command = "trap 'exit 3' INT; while :; do sleep 0.1; done";
        let out = start(command, None, YIELD_MIN, false, quiet()).await;
        let id = session_id(&out);
        let group = kept().into_iter().find(|r| r.id == id).unwrap().group;
        assert!(stop(id));
        assert_eq!(session(id), None);
        assert!(!stop(id), "a second stop finds nothing");
        // Well inside the grace, so it was the ctrl-c that ended it.
        stopped_within(group.unwrap(), STOP_GRACE / 2).await;
        assert!(
            write(id, "", TICK, quiet())
                .await
                .starts_with("no running session")
        );
    }

    #[tokio::test]
    async fn a_stopped_session_that_ignores_ctrl_c_is_killed_after_the_grace() {
        let out = start("trap '' INT; sleep 30", None, YIELD_MIN, false, quiet()).await;
        let id = session_id(&out);
        let group = kept().into_iter().find(|r| r.id == id).unwrap().group;
        let begun = Instant::now();
        assert!(stop(id));
        stopped_within(group.unwrap(), STOP_GRACE * 3).await;
        assert!(begun.elapsed() >= STOP_GRACE, "{:?}", begun.elapsed());
    }

    #[tokio::test]
    #[allow(unsafe_code)]
    async fn a_stopped_session_kills_the_jobs_its_ctrl_c_left_running() {
        let out = start(
            "sleep 301 & echo $!; sleep 100",
            None,
            YIELD_MIN,
            false,
            quiet(),
        )
        .await;
        let id = session_id(&out);
        let begun = Instant::now();
        let job: i32 = loop {
            let tail = kept().into_iter().find(|r| r.id == id).unwrap().tail;
            if let Ok(pid) = tail.trim().parse() {
                break pid;
            }
            assert!(
                begun.elapsed() < Duration::from_secs(5),
                "no pid in {tail:?}"
            );
            tokio::time::sleep(TICK).await;
        };
        assert!(stop(id));
        let begun = Instant::now();
        // SAFETY: signal 0 only checks that the process exists.
        while unsafe { libc::kill(job, 0) } == 0 {
            assert!(
                begun.elapsed() < STOP_GRACE * 3,
                "the `&` job outlived the stop"
            );
            tokio::time::sleep(TICK).await;
        }
    }

    #[test]
    fn a_cut_tail_starts_on_a_whole_character_and_blanks_a_cut_secret() {
        crate::redact::register("bash-tail-secret-0b7d");
        let mut shared = Shared {
            output: Kept::default(),
            pending: Vec::new(),
            open: false,
            recent: "é-tail-secret-0b7d ok".bytes().skip(1).collect(),
            recent_cut: true,
            stopping: false,
            spill: None,
        };
        assert_eq!(recent(&shared, false), "[REDACTED] ok");
        shared.recent_cut = false;
        shared.recent = "\u{1b}[1mbold\u{1b}[0m\r\n".bytes().collect();
        assert_eq!(recent(&shared, true), "bold\n");
    }

    #[tokio::test]
    async fn a_quick_command_finishes_in_one_call() {
        let out = start("echo hi", None, YIELD, false, quiet()).await;
        assert!(out.starts_with("exit code: 0\nhi\n"), "{out}");
    }

    #[tokio::test]
    async fn a_tty_session_takes_typed_input_and_strips_the_terminal_codes() {
        let command = "printf '\\033[1;32mready\\033[0m\\n'; read line; echo \"got $line\"";
        let out = start(command, None, Duration::from_millis(500), true, quiet()).await;
        let id = session_id(&out);
        assert!(out.contains("\nready\n"), "{out}");
        assert!(!out.contains('\u{1b}') && !out.contains('\r'), "{out:?}");
        assert!(check_input(id, "hello\n").is_ok());

        let out = write(id, "hello\n", Duration::from_secs(5), quiet()).await;
        assert_eq!(outcome(&out), Some(Outcome::Succeeded), "{out}");
        assert!(out.contains("got hello"), "{out}");
        assert!(!out.contains('\r'), "{out:?}");
    }

    #[tokio::test]
    async fn a_tty_session_handles_successive_prompts_without_newlines() {
        let command = "printf 'Name: '; read name; printf 'Confirm: '; read answer; \
                       printf 'accepted %s %s\\n' \"$name\" \"$answer\"";
        let out = start(command, None, Duration::from_millis(500), true, quiet()).await;
        let id = session_id(&out);
        assert!(out.contains("Name: "), "{out}");

        let out = write(
            id,
            "test contributor\n",
            Duration::from_millis(500),
            quiet(),
        )
        .await;
        assert_eq!(outcome(&out), Some(Outcome::Running(id)), "{out}");
        assert!(out.contains("Confirm: "), "{out}");

        let out = write(id, "yes\n", Duration::from_secs(5), quiet()).await;
        assert_eq!(outcome(&out), Some(Outcome::Succeeded), "{out}");
        assert!(out.contains("accepted test contributor yes"), "{out}");
        assert!(check_input(id, "more\n").is_err());
    }

    /// The policy reads the session's command and the line it has so far, so a line
    /// finished across two writes is ruled on whole.
    #[tokio::test]
    async fn typing_into_a_shell_session_is_ruled_on_as_the_line_it_finishes() {
        use crate::permissions::{Mode, Policy, Rules, Trust};
        let dir = std::env::temp_dir().join(format!("bhai-stdin-{}", uuid::Uuid::new_v4()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let policy = Policy::new(Mode::Auto, Rules::default(), None, repo.clone())
            .with_trust(Trust::new(&dir.join("config"), &repo));
        policy.trust().unwrap();

        let shell = "bash --norc --noprofile";
        let out = start(shell, None, Duration::from_millis(300), true, quiet()).await;
        let id = session_id(&out);
        let typed = |chars: &str| json!({ "session_id": id, "chars": chars });
        assert!(policy.judgeable("write_stdin", &typed("cat .e")).is_ok());
        write(id, "cat .e", Duration::from_millis(250), quiet()).await;
        assert_eq!(policy.judgeable("write_stdin", &typed("nv\n")), Ok(()));
        write(id, "\u{3}", Duration::from_millis(250), quiet()).await;
        assert!(policy.judgeable("write_stdin", &typed("nv\n")).is_ok());
        write(id, "exit\n", Duration::from_secs(5), quiet()).await;

        let out = start("cat", None, Duration::from_millis(300), true, quiet()).await;
        let id = session_id(&out);
        assert_eq!(
            policy.judgeable("write_stdin", &json!({ "session_id": id, "chars": "x\n" })),
            Ok(())
        );
        write(id, "\u{4}", Duration::from_secs(5), quiet()).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_panic_holding_the_sessions_does_not_wait_on_itself() {
        let held = sessions();
        let begun = Instant::now();
        kill_all_panicking();
        assert!(begun.elapsed() < Duration::from_secs(5));
        drop(held);
    }

    /// Set in the copy of the test binary that `a_signal_ends_the_sessions_with_bhai`
    /// starts, to the file it writes its session's process group to.
    const SIGNALLED: &str = "BHAI_TEST_SIGNALLED";

    /// The test runs itself again as the process to signal, since the signal kills it.
    #[test]
    fn a_signal_ends_the_sessions_with_bhai() {
        if let Some(file) = std::env::var_os(SIGNALLED) {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                kill_all_on_signal().unwrap();
                let out = start("sleep 600", None, YIELD_MIN, false, quiet()).await;
                let group = sessions().live[&session_id(&out)].group.unwrap();
                std::fs::write(&file, group.to_string()).unwrap();
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
            return;
        }
        let file = std::env::temp_dir().join(format!("bhai-signal-{}", uuid::Uuid::new_v4()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["a_signal_ends_the_sessions_with_bhai", "--nocapture"])
            .env(SIGNALLED, &file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let begun = Instant::now();
        let group = loop {
            if let Some(group) = std::fs::read_to_string(&file)
                .ok()
                .and_then(|g| g.parse::<i32>().ok())
            {
                break group;
            }
            assert!(begun.elapsed() < Duration::from_secs(20), "no session");
            std::thread::sleep(Duration::from_millis(50));
        };
        let alive = || {
            #[allow(unsafe_code)]
            // SAFETY: signal 0 only asks whether the group exists.
            let sent = unsafe { libc::killpg(group, 0) };
            sent == 0
        };
        assert!(alive());
        let pid = i32::try_from(child.id()).unwrap();
        #[allow(unsafe_code)]
        // SAFETY: only sends a signal, to the child started above.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        // The killed group is reaped by whatever inherits it, which takes a moment.
        let killed = Instant::now();
        while alive() && killed.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_file(&file);
        assert!(!alive(), "session {group} outlived bhai");
    }

    /// What the judge rules on, and caches its verdict under, is the line that runs, not
    /// the last piece of it.
    #[tokio::test]
    async fn a_line_typed_in_pieces_reaches_the_judge_whole() {
        use crate::tools::Tool;
        let shell = "bash --norc --noprofile";
        let out = start(shell, None, Duration::from_millis(300), true, quiet()).await;
        let id = session_id(&out);
        let typed = |chars: &str| json!({ "session_id": id, "chars": chars });
        let stdin = crate::tools::stdin::WriteStdin;
        let first = stdin.describe(&typed("echo one | ca")).unwrap();
        assert_eq!(
            first,
            format!("type \"echo one | ca\" into session {id}: {shell}")
        );
        write(id, "echo one | ca", Duration::from_millis(250), quiet()).await;
        let args = typed("t\n");
        let summary = stdin.describe(&args).unwrap();
        let (target, _) = crate::judge::target(crate::tools::stdin::NAME, &args, &summary);
        assert!(target.contains("\"echo one | cat\\n\""), "{target}");
        // A bare enter after one line is not the same call as after another.
        write(id, "t\n", Duration::from_millis(250), quiet()).await;
        assert_eq!(
            stdin.describe(&typed("\n")).unwrap(),
            format!("type \"\\n\" into session {id}: {shell}")
        );
        write(id, "ls", Duration::from_millis(250), quiet()).await;
        assert!(stdin.describe(&typed("\n")).unwrap().contains("\"ls\\n\""));
        let cancel = AtomicBool::new(true);
        let live = Live {
            cancel: &cancel,
            ..quiet()
        };
        let out = write(id, "", Duration::from_secs(5), live).await;
        assert_eq!(outcome(&out), Some(Outcome::Killed), "{out}");
    }

    #[tokio::test]
    async fn a_session_without_a_terminal_only_takes_ctrl_c() {
        let start_at = Instant::now();
        let out = start("sleep 30", None, YIELD_MIN, false, quiet()).await;
        let id = session_id(&out);
        let err = check_input(id, "y\n").unwrap_err();
        assert!(err.contains("tty: true"), "{err}");
        let out = write(id, "\u{3}", Duration::from_secs(5), quiet()).await;
        assert!(
            !matches!(outcome(&out), Some(Outcome::Running(_)) | None),
            "{out}"
        );
        assert!(start_at.elapsed() < Duration::from_secs(5), "{out}");
        assert_eq!(session(id), None);
    }

    #[tokio::test]
    async fn an_interrupt_while_polling_kills_the_session() {
        let out = start("sleep 30", None, YIELD_MIN, false, quiet()).await;
        let id = session_id(&out);
        let cancel = AtomicBool::new(true);
        let live = Live {
            progress: &|_| {},
            cancel: &cancel,
            conversation: None,
        };
        let start_at = Instant::now();
        let out = write(id, "", YIELD_MAX, live).await;
        assert!(start_at.elapsed() < Duration::from_secs(2), "{out}");
        assert_eq!(outcome(&out), Some(Outcome::Killed), "{out}");
        assert_eq!(session(id), None);
    }

    /// Nobody reads between polls, so without the reader a chatty command would stop
    /// on a full pipe until the next one.
    #[tokio::test]
    async fn output_is_read_between_polls() {
        let command = "sleep 0.5; yes line | head -n 100000; echo finished";
        let out = start(command, None, YIELD_MIN, false, quiet()).await;
        let id = session_id(&out);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let polled = Instant::now();
        let out = write(id, "", Duration::from_secs(10), quiet()).await;
        assert!(polled.elapsed() < Duration::from_secs(1), "{out}");
        assert!(out.starts_with("exit code: 0\n"), "{out}");
        assert!(
            out.contains("bytes trimmed") && out.contains("finished"),
            "{out}"
        );
        assert!(out.contains("[output: 100001 lines, "), "{out}");
    }

    #[tokio::test]
    async fn output_nobody_polls_for_is_not_queued_past_the_cap() {
        let command = "yes line | head -n 200000; echo finished";
        let proc = Proc::spawn(command, None, None, false, None).unwrap();
        while proc.lock().open {
            tokio::time::sleep(TICK).await;
        }
        let pending = std::mem::take(&mut proc.lock().pending);
        assert!(pending.len() <= KEEP, "{}", pending.len());
        assert!(pending.ends_with(b"line\nfinished\n"));
    }

    #[test]
    fn a_cut_queue_starts_on_a_whole_character() {
        let mut pending = Vec::new();
        queue(&mut pending, "é".repeat(KEEP).as_bytes());
        queue(&mut pending, b"x");
        assert!(pending.len() <= KEEP);
        assert!(std::str::from_utf8(&pending).unwrap().ends_with("éx"));
    }

    #[test]
    fn terminal_output_is_read_as_the_text_it_shows() {
        assert_eq!(plain("\u{1b}[1;31mred\u{1b}[0m\r\n"), "red\n");
        assert_eq!(plain("\u{1b}]0;title\u{7}a\u{1b}]8;;x\u{1b}\\b"), "ab");
        assert_eq!(plain("10%\r50%\r100%\r\ndone"), "100%\ndone");
        assert_eq!(plain("\u{1b}(Bok\u{1b}="), "ok");
    }

    #[test]
    fn a_call_asks_for_a_session_with_its_wait_clamped() {
        assert_eq!(parse_yield(&json!({})), Ok(YIELD));
        assert_eq!(parse_yield(&json!({"yield_time_ms": 1})), Ok(YIELD_MIN));
        assert_eq!(
            parse_yield(&json!({"yield_time_ms": 10_000_000})),
            Ok(YIELD_MAX)
        );
        assert!(parse_yield(&json!({"yield_time_ms": -1})).is_err());
        assert!(parse_tty(&json!({"tty": "yes"})).is_err());
        let args = json!({"command": "python3", "tty": true});
        assert_eq!(Bash.describe(&args).unwrap(), "python3  (tty)");
        assert_eq!(
            outcome("Process running with session ID 12\n"),
            Some(Outcome::Running(12))
        );
        assert!(Outcome::Running(12).ok());
    }

    #[tokio::test]
    async fn stopping_a_session_releases_a_long_poll() {
        let out = start("sleep 60", None, YIELD_MIN, false, quiet()).await;
        let id = session_id(&out);
        let proc = Arc::clone(&sessions().live[&id].proc);
        let poll = tokio::spawn(async move { write(id, "", YIELD_MAX, quiet()).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while proc.try_lock().is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(stop(id));
        let out = tokio::time::timeout(Duration::from_secs(2), poll)
            .await
            .unwrap()
            .unwrap();
        assert!(out.contains("session stopped by the user"), "{out}");
        assert!(session(id).is_none());
        tokio::time::timeout(Duration::from_secs(5), async {
            while proc.lock().await.status.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn long_waits_return_on_exit_and_timestamp_each_result() {
        assert_eq!(
            parse_yield(&json!({"yield_time_ms": 600_000})),
            Ok(Duration::from_secs(600))
        );
        let started = Instant::now();
        let out = start("printf done", None, YIELD_MAX, false, quiet()).await;
        assert_eq!(outcome(&out), Some(Outcome::Succeeded));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(out.contains("[local time: "), "{out}");

        let out = start("sleep 1; printf done", None, YIELD_MIN, false, quiet()).await;
        let id = session_id(&out);
        assert!(out.contains("[local time: "), "{out}");
        let started = Instant::now();
        let out = write(id, "", YIELD_MAX, quiet()).await;
        assert_eq!(outcome(&out), Some(Outcome::Succeeded));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(out.contains("[local time: "), "{out}");
        assert!(session(id).is_none());
    }

    #[tokio::test]
    async fn the_line_count_includes_trimmed_output() {
        let out = run("yes | head -n 200000", None, quiet()).await;
        assert!(out.contains("bytes trimmed"), "{out}");
        assert!(out.contains("\n[output: 200000 lines, "), "{out}");
    }
}
