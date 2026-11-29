//! Lifecycle hook configuration and bounded command, HTTP, MCP tool, prompt and agent
//! handlers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::task::futures::TaskLocalFuture;

const OUTPUT_LIMIT: u64 = 64 * 1024;
/// Model calls an agent handler may make before it must have answered, as in Claude Code.
pub const AGENT_TURNS: usize = 50;

/// The project's hook file, under the working directory.
pub const PROJECT: &str = ".bhai/hooks.json";

/// Lifecycle points understood by the hook configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub enum Event {
    SessionStart,
    Setup,
    SessionEnd,
    UserPromptSubmit,
    UserPromptExpansion,
    PreToolUse,
    PermissionRequest,
    PermissionDenied,
    PostToolUse,
    PostToolUseFailure,
    PostToolBatch,
    Notification,
    MessageDisplay,
    SubagentStart,
    SubagentStop,
    TaskCreated,
    TaskCompleted,
    Stop,
    StopFailure,
    TeammateIdle,
    InstructionsLoaded,
    ConfigChange,
    CwdChanged,
    DirectoryAdded,
    FileChanged,
    WorktreeCreate,
    WorktreeRemove,
    PreCompact,
    PostCompact,
    PreModelSwitch,
    PostModelSwitch,
    Elicitation,
    ElicitationResult,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    hooks: BTreeMap<Event, Vec<Group>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    #[serde(default)]
    matcher: String,
    hooks: Vec<Handler>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Handler {
    Command {
        command: String,
        #[serde(default)]
        timeout: Option<u64>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        timeout: Option<u64>,
    },
    /// Run as an `mcp_call`, so the call is decided as the model's own would be.
    McpTool {
        server: String,
        tool: String,
        /// String values take `${path}` from the hook input.
        #[serde(default)]
        input: serde_json::Map<String, Value>,
        #[serde(default)]
        timeout: Option<u64>,
    },
    Prompt {
        prompt: String,
        #[serde(default)]
        model: Option<String>,
        /// Where `ok: false` would end the turn, hand the reason back instead.
        #[serde(default, rename = "continueOnBlock")]
        continue_on_block: bool,
        #[serde(default)]
        timeout: Option<u64>,
    },
    Agent {
        prompt: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        timeout: Option<u64>,
    },
}

impl Handler {
    fn configured(&self) -> Option<u64> {
        let (Self::Command { timeout, .. }
        | Self::Http { timeout, .. }
        | Self::McpTool { timeout, .. }
        | Self::Prompt { timeout, .. }
        | Self::Agent { timeout, .. }) = self;
        *timeout
    }

    /// SessionEnd holds up the exit, so as in Claude Code it gets 1.5 seconds unless the
    /// handler asks for more, and never more than 60. PreModelSwitch holds up `/model`.
    fn timeout(&self, event: Event) -> Duration {
        match (event, self.configured()) {
            (Event::SessionEnd, None) => Duration::from_millis(1500),
            (Event::SessionEnd, Some(secs)) => Duration::from_secs(secs.min(60)),
            (Event::PreModelSwitch, None) => Duration::from_secs(30),
            (_, None) if matches!(self, Self::Prompt { .. }) => Duration::from_secs(30),
            (_, timeout) => Duration::from_secs(timeout.unwrap_or(60)),
        }
    }

    fn validate(&self, event: Event) -> Result<()> {
        if self
            .configured()
            .is_some_and(|secs| secs == 0 || secs > 600)
        {
            bail!("hook timeout must be between 1 and 600 seconds");
        }
        match self {
            Self::Command { command, .. } if command.trim().is_empty() => {
                bail!("hook command is empty");
            }
            Self::McpTool { server, tool, .. } if server.is_empty() || tool.is_empty() => {
                bail!("MCP tool hooks need a server and a tool");
            }
            Self::McpTool { .. } if event == Event::Setup => {
                bail!("Setup runs only command hooks");
            }
            Self::Prompt { prompt, .. } | Self::Agent { prompt, .. }
                if prompt.trim().is_empty() =>
            {
                bail!("hook prompt is empty");
            }
            // Claude Code takes prompt handlers on PermissionRequest, but not agents.
            Self::Prompt { .. } if !judges(event) && event != Event::PermissionRequest => {
                bail!("{event:?} does not take prompt hooks");
            }
            Self::Agent { .. } if !judges(event) => {
                bail!("{event:?} does not take agent hooks");
            }
            Self::Http { url, .. } => {
                let url = reqwest::Url::parse(url)?;
                if !matches!(url.scheme(), "http" | "https")
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    bail!("HTTP hooks require an http or https URL without embedded credentials");
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// The identifiers every handler is told: whose session, which transcript, and the child
/// agent it fires in, if any.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scope {
    pub session_id: String,
    pub transcript_path: Option<PathBuf>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub agent_transcript_path: Option<PathBuf>,
    /// What prompt, agent and MCP tool handlers run on; without it they run nowhere.
    pub runtime: Option<Backends>,
}

/// The session's model, permissions and MCP servers, as the handlers that need them see
/// them. Tests stand in a fake.
pub trait Runtime: Send + Sync {
    /// One model call with no tools, on `model` or the session's: the answer's text.
    fn ask<'a>(
        &'a self,
        model: Option<&'a str>,
        instructions: &'a str,
        text: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<String>>;

    /// A verifier that may read and search under the session's permissions before it
    /// answers, in at most `turns` model calls: its final text.
    fn verify<'a>(
        &'a self,
        model: Option<&'a str>,
        instructions: &'a str,
        text: &'a str,
        turns: usize,
    ) -> futures_util::future::BoxFuture<'a, Result<String>>;

    /// `mcp__server__tool` called with `input` under the session's permissions: what it
    /// answered and whether it succeeded.
    fn mcp<'a>(
        &'a self,
        name: &'a str,
        input: Value,
    ) -> futures_util::future::BoxFuture<'a, (String, bool)>;
}

#[derive(Clone)]
pub struct Backends(pub Arc<dyn Runtime>);

impl std::fmt::Debug for Backends {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Backends")
    }
}

impl PartialEq for Backends {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

tokio::task_local! {
    static SCOPE: Scope;
    /// Set while a handler runs, so nothing it does fires another hook.
    static HANDLING: ();
}

fn handling() -> bool {
    HANDLING.try_with(|_| ()).is_ok()
}

impl Scope {
    /// The scope of the task this runs on; empty outside any session.
    pub fn current() -> Self {
        SCOPE.try_with(Clone::clone).unwrap_or_default()
    }

    /// The same session, as seen from inside child `id`.
    pub fn child(&self, id: &str, identity: &str, transcript: Option<&Path>) -> Self {
        Self {
            agent_id: Some(id.to_string()),
            agent_type: Some(identity.to_string()),
            agent_transcript_path: transcript.map(Path::to_path_buf),
            ..self.clone()
        }
    }

    pub fn run<F: std::future::Future>(self, future: F) -> TaskLocalFuture<Self, F> {
        SCOPE.scope(self, future)
    }

    /// `future` with the current scope, for a task spawned off this one.
    pub fn inherit<F: std::future::Future>(future: F) -> TaskLocalFuture<Self, F> {
        Self::current().run(future)
    }

    fn fill(&self, object: &mut serde_json::Map<String, Value>) {
        if !self.session_id.is_empty() {
            object.insert("session_id".into(), json!(self.session_id));
        }
        let fields = [
            (
                "transcript_path",
                self.transcript_path.as_ref().map(|p| json!(p)),
            ),
            ("agent_id", self.agent_id.as_ref().map(|id| json!(id))),
            (
                "agent_type",
                self.agent_type.as_ref().map(|kind| json!(kind)),
            ),
            (
                "agent_transcript_path",
                self.agent_transcript_path.as_ref().map(|p| json!(p)),
            ),
        ];
        for (key, value) in fields {
            if let Some(value) = value {
                object.insert(key.into(), value);
            }
        }
    }
}

/// Loaded handlers. Project files are only read when the caller grants project trust.
#[derive(Debug, Default)]
pub struct Hooks {
    settings: Vec<Settings>,
    cwd: PathBuf,
    /// The permission mode under Claude Code's names, sent with every event.
    mode: Option<&'static str>,
}

/// Effects returned to the lifecycle owner; errors are never permission approvals.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub blocked: Option<String>,
    /// `continue: false`: whatever the event, the turn goes no further.
    pub halt: Option<String>,
    pub ask: bool,
    /// A PermissionDenied handler said the model may try the call again.
    pub retry: bool,
    pub title: Option<String>,
    pub updated_input: Option<Value>,
    pub context: Vec<String>,
    pub notices: Vec<String>,
}

impl Hooks {
    /// Load bhai's dedicated hook files, not Claude Code's executable configuration.
    pub async fn load(home: Option<&Path>, cwd: &Path, trusted: bool) -> (Self, Vec<String>) {
        let mut paths = Vec::new();
        if let Some(home) = home {
            paths.push(home.join(".config/bhai/hooks.json"));
        }
        if trusted {
            paths.push(cwd.join(PROJECT));
        }
        let mut loaded = Self {
            settings: Vec::new(),
            cwd: cwd.to_path_buf(),
            mode: None,
        };
        let mut notices = Vec::new();
        for path in paths {
            match Self::read(&path).await {
                Ok(Some(settings)) => {
                    for event in settings.hooks.keys() {
                        if !wired(*event) {
                            notices.push(format!(
                                "hooks in {}: {event:?} is not yet wired into the built-in runtime",
                                path.display()
                            ));
                        }
                    }
                    loaded.settings.push(settings);
                }
                Ok(None) => {}
                Err(error) => notices.push(format!("hooks in {}: {error:#}", path.display())),
            }
        }
        (loaded, notices)
    }

    /// Run handlers in the registry's worktree while retaining the configuration roots.
    pub fn with_workdir(mut self, cwd: &Path) -> Self {
        self.cwd = cwd.to_path_buf();
        self
    }

    pub fn with_mode(mut self, mode: crate::permissions::Mode) -> Self {
        self.mode = Some(match mode {
            crate::permissions::Mode::Ask => "default",
            crate::permissions::Mode::Auto => "auto",
            crate::permissions::Mode::Bypass => "bypassPermissions",
        });
        self
    }

    /// The hooks `policy` puts in force, with its mode, run in its working directory.
    pub async fn of(policy: &crate::permissions::Policy) -> (Self, Vec<String>) {
        let (home, cwd, trusted) = policy.hook_roots();
        if handling() {
            return (Self::default(), Vec::new());
        }
        let (hooks, notices) = Self::load(home, cwd, trusted).await;
        (hooks.with_mode(policy.mode()), notices)
    }

    /// Whether any handler is configured for `event`, so a caller can skip building input.
    pub fn any(&self, event: Event) -> bool {
        !handling() && self.settings.iter().any(|s| s.hooks.contains_key(&event))
    }

    async fn read(path: &Path) -> Result<Option<Settings>> {
        let file = match tokio::fs::File::open(path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let bytes = bounded(file).await?;
        let settings: Settings = serde_json::from_slice(&bytes)?;
        for (event, groups) in &settings.hooks {
            for group in groups {
                validate_matcher(&group.matcher)?;
                for handler in &group.hooks {
                    handler.validate(*event)?;
                }
            }
        }
        Ok(Some(settings))
    }

    /// Run matching handlers in configuration order with a deadline on each handler.
    pub fn fire<'a>(
        &'a self,
        event: Event,
        matcher: &'a str,
        mut input: Value,
    ) -> futures_util::future::BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let mut outcome = Outcome::default();
            if crate::privacy::active() || handling() {
                return outcome;
            }
            let Some(object) = input.as_object_mut() else {
                outcome.notices.push("hook input must be an object".into());
                return outcome;
            };
            object.insert("hook_event_name".into(), json!(event));
            object.insert("cwd".into(), json!(self.cwd));
            if let Some(mode) = self.mode {
                object.insert("permission_mode".into(), json!(mode));
            }
            let scope = Scope::current();
            scope.fill(object);
            let runtime = scope.runtime.map(|backends| backends.0);
            let mut groups: Vec<&Group> = Vec::new();
            for settings in &self.settings {
                if let Some(found) = settings.hooks.get(&event) {
                    groups.extend(found);
                }
            }
            for group in groups {
                if takes_matcher(event) && !matches(&group.matcher, matcher) {
                    continue;
                }
                for handler in &group.hooks {
                    let deadline = handler.timeout(event);
                    if matches!(handler, Handler::Prompt { .. } | Handler::Agent { .. }) {
                        let judged =
                            HANDLING.scope((), judge(runtime.as_deref(), handler, event, &input));
                        match tokio::time::timeout(deadline, judged).await {
                            Ok(Ok(Some(verdict))) => verdict.apply(event, &mut outcome),
                            Ok(Ok(None)) => {}
                            Ok(Err(error)) => {
                                outcome.notices.push(format!("hook failed: {error:#}"))
                            }
                            Err(_) => outcome.notices.push("hook timed out".into()),
                        }
                        continue;
                    }
                    let run = HANDLING.scope((), self.run(runtime.as_deref(), handler, &input));
                    let result = tokio::time::timeout(deadline, run).await;
                    match result {
                        Ok(Ok((code, stdout, stderr))) => {
                            if code == 2 {
                                if blocks(event) {
                                    outcome.blocked = Some(if stderr.trim().is_empty() {
                                        "Blocked by a lifecycle hook".into()
                                    } else {
                                        stderr.trim().to_string()
                                    });
                                } else {
                                    outcome.notices.push(stderr);
                                }
                            } else if code != 0 {
                                outcome
                                    .notices
                                    .push(format!("hook exited with {code}: {}", stderr.trim()));
                            } else if !stdout.trim().is_empty() {
                                match serde_json::from_str::<Value>(&stdout) {
                                    Ok(value) if value.is_object() || !plain(event) => {
                                        apply(event, &value, &mut outcome)
                                    }
                                    _ if plain(event) => {
                                        outcome.context.push(stdout.trim().to_string())
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        outcome.notices.push(format!("invalid hook JSON: {error}"))
                                    }
                                }
                            }
                        }
                        Ok(Err(error)) => outcome.notices.push(format!("hook failed: {error:#}")),
                        // A switch nobody answered for is not taken, as in Claude Code.
                        Err(_) if event == Event::PreModelSwitch => {
                            outcome.blocked = Some("a PreModelSwitch hook timed out".into());
                            outcome.notices.push("hook timed out".into());
                        }
                        Err(_) => outcome.notices.push("hook timed out".into()),
                    }
                }
            }
            outcome
        })
    }

    async fn run(
        &self,
        runtime: Option<&dyn Runtime>,
        handler: &Handler,
        input: &Value,
    ) -> Result<(i32, String, String)> {
        match handler {
            // The tool's text stands as a command's stdout would.
            Handler::McpTool {
                server,
                tool,
                input: arguments,
                ..
            } => {
                let runtime = runtime.context("MCP tool hooks need a session to run in")?;
                let name = format!("mcp__{server}__{tool}");
                let arguments = substitute(&Value::Object(arguments.clone()), input);
                let (text, ok) = runtime.mcp(&name, arguments).await;
                if !ok {
                    bail!("{name}: {}", text.trim());
                }
                if text.len() > OUTPUT_LIMIT as usize {
                    bail!("hook output exceeds 64 KiB");
                }
                Ok((0, text, String::new()))
            }
            Handler::Prompt { .. } | Handler::Agent { .. } => {
                bail!("prompt and agent hooks answer with a verdict")
            }
            Handler::Command { command, .. } => {
                let mut process = tokio::process::Command::new("/bin/bash");
                crate::childenv::scrub(&mut process);
                let configured = crate::childenv::configured();
                configured.apply(&mut process);
                configured.apply_path(&mut process);
                crate::childenv::non_interactive(&mut process);
                process
                    .args(["-c", command])
                    .current_dir(&self.cwd)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .env("BHAI_PROJECT_DIR", &self.cwd)
                    .env("CLAUDE_PROJECT_DIR", &self.cwd);
                #[cfg(unix)]
                process.process_group(0);
                let mut child = process.spawn().context("starting hook command")?;
                #[cfg(unix)]
                let _group = ProcessGroup(child.id().context("hook process id unavailable")?);
                let mut stdin = child.stdin.take().context("hook stdin unavailable")?;
                let stdout = child.stdout.take().context("hook stdout unavailable")?;
                let stderr = child.stderr.take().context("hook stderr unavailable")?;
                let bytes = serde_json::to_vec(input)?;
                let write = async move {
                    let result = async {
                        stdin.write_all(&bytes).await?;
                        stdin.shutdown().await
                    }
                    .await;
                    match result {
                        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                        other => other,
                    }
                };
                let ((), stdout, stderr) =
                    tokio::try_join!(write, bounded(stdout), bounded(stderr))?;
                let status = child.wait().await?;
                Ok((
                    status.code().unwrap_or(1),
                    String::from_utf8(stdout)?,
                    String::from_utf8(stderr)?,
                ))
            }
            Handler::Http { url, headers, .. } => {
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?;
                let mut request = client.post(url).json(input);
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                let mut response = request.send().await?;
                if !response.status().is_success() {
                    bail!("HTTP hook returned {}", response.status());
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    if bytes.len() + chunk.len() > OUTPUT_LIMIT as usize {
                        bail!("hook output exceeds 64 KiB");
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok((0, String::from_utf8(bytes)?, String::new()))
            }
        }
    }
}

#[cfg(unix)]
struct ProcessGroup(u32);

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // The group is created for this hook alone, including its descendants.
        #[allow(unsafe_code)]
        unsafe {
            libc::killpg(self.0 as libc::pid_t, libc::SIGKILL);
        }
    }
}

async fn bounded(reader: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(OUTPUT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > OUTPUT_LIMIT {
        return Err(std::io::Error::other("hook output exceeds 64 KiB"));
    }
    Ok(bytes)
}

const PROMPT_INSTRUCTIONS: &str = "You check a condition for a coding agent's lifecycle hook. \
The hook's instructions and its JSON input follow. Answer with one JSON object and nothing \
else: {\"ok\": true} when the condition holds, or {\"ok\": false, \"reason\": \"...\"} when it \
does not, the reason saying what is missing. Add \"impossible\": true only when the condition \
can never hold, so asking again would not help.";

const AGENT_INSTRUCTIONS: &str = "You verify a condition for a coding agent's lifecycle hook. \
The hook's instructions and its JSON input follow. Read files and run read-only commands as \
you need to check it, and change nothing. Then answer with one JSON object and nothing else: \
{\"ok\": true} when the condition holds, or {\"ok\": false, \"reason\": \"...\"} when it does \
not, the reason saying what is missing.";

/// What a prompt or agent handler decided.
#[derive(Debug, Deserialize, PartialEq)]
struct Verdict {
    ok: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    impossible: bool,
    /// Hand the reason back rather than end the turn; agents always do.
    #[serde(skip)]
    carry_on: bool,
}

impl Verdict {
    /// Read the model's answer. Anything that does not hold the agreed object is an
    /// error, so it never counts as a decision.
    fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        let object = text
            .find('{')
            .zip(text.rfind('}'))
            .filter(|(start, end)| start < end)
            .map_or(text, |(start, end)| &text[start..=end]);
        serde_json::from_str(object).context("the hook model did not answer {\"ok\": ...}")
    }

    /// `ok: false` as Claude Code takes it on `event`. bhai ends a turn only where a
    /// handler can already halt it, so elsewhere a refusal is the event's own block.
    fn apply(self, event: Event, outcome: &mut Outcome) {
        if self.ok {
            return;
        }
        let reason = self
            .reason
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| "Blocked by a lifecycle hook".into());
        match event {
            Event::Stop | Event::SubagentStop if self.impossible => {}
            Event::PreToolUse => {
                if !self.carry_on {
                    outcome.halt = Some(reason.clone());
                }
                outcome.blocked = Some(reason);
            }
            Event::PostToolUse if !self.carry_on => {
                outcome.halt = Some(reason.clone());
                outcome.context.push(reason);
            }
            Event::PostToolUse | Event::PostToolUseFailure => outcome.context.push(reason),
            _ => outcome.blocked = Some(reason),
        }
    }
}

/// A prompt or agent handler's verdict, `None` for one that has nothing to decide here.
async fn judge(
    runtime: Option<&dyn Runtime>,
    handler: &Handler,
    event: Event,
    input: &Value,
) -> Result<Option<Verdict>> {
    // No verdict decides these: the denial already happened, and a request is denied
    // only through a command handler's decision. So no model is asked.
    if matches!(event, Event::PermissionDenied | Event::PermissionRequest) {
        return Ok(None);
    }
    let runtime = runtime.context("prompt and agent hooks need a session model")?;
    let text = match handler {
        Handler::Prompt { prompt, model, .. } => {
            runtime
                .ask(
                    model.as_deref(),
                    PROMPT_INSTRUCTIONS,
                    &render(prompt, input),
                )
                .await?
        }
        Handler::Agent { prompt, model, .. } => {
            runtime
                .verify(
                    model.as_deref(),
                    AGENT_INSTRUCTIONS,
                    &render(prompt, input),
                    AGENT_TURNS,
                )
                .await?
        }
        _ => return Ok(None),
    };
    if text.len() > OUTPUT_LIMIT as usize {
        bail!("hook output exceeds 64 KiB");
    }
    let mut verdict = Verdict::parse(&text)?;
    match handler {
        Handler::Prompt {
            continue_on_block, ..
        } => verdict.carry_on = *continue_on_block,
        _ => {
            verdict.carry_on = true;
            verdict.impossible = false;
        }
    }
    Ok(Some(verdict))
}

/// `prompt` with `$ARGUMENTS` replaced by the input and `\$` by `$`; the input goes after
/// a prompt that never asks for it, since the model cannot judge without it.
fn render(prompt: &str, input: &Value) -> String {
    let arguments = input.to_string();
    let mut out = String::with_capacity(prompt.len());
    let mut placed = false;
    let mut rest = prompt;
    while let Some(at) = rest.find(['$', '\\']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix("\\$") {
            out.push('$');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("$ARGUMENTS") {
            out.push_str(&arguments);
            placed = true;
            rest = after;
        } else {
            out.push_str(&rest[..1]);
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    if !placed {
        out.push_str("\n\nHook input:\n");
        out.push_str(&arguments);
    }
    out
}

/// `template` with each `${path}` in its strings replaced by that field of `input`, a
/// dotted path such as `tool_input.file_path`; a missing field is empty.
fn substitute(template: &Value, input: &Value) -> Value {
    match template {
        Value::String(text) => {
            let mut out = String::new();
            let mut rest = text.as_str();
            while let Some(start) = rest.find("${") {
                let Some(len) = rest[start..].find('}') else {
                    break;
                };
                out.push_str(&rest[..start]);
                let path = &rest[start + 2..start + len];
                let found = path.split('.').try_fold(input, |value, key| match value {
                    Value::Array(items) => key.parse::<usize>().ok().and_then(|i| items.get(i)),
                    _ => value.get(key),
                });
                match found {
                    Some(Value::String(value)) => out.push_str(value),
                    Some(Value::Null) | None => {}
                    Some(value) => out.push_str(&value.to_string()),
                }
                rest = &rest[start + len + 1..];
            }
            out.push_str(rest);
            Value::String(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| substitute(v, input)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), substitute(value, input)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn validate_matcher(pattern: &str) -> Result<()> {
    if pattern
        .chars()
        .any(|c| matches!(c, '[' | ']' | '(' | ')' | '\\' | '+' | '?' | '^' | '$'))
    {
        bail!(
            "hook matchers currently support exact names, * and | alternatives, not regular expressions"
        );
    }
    if pattern.split('|').any(|p| p.contains('*') && p != "*") {
        bail!("hook matcher * must stand alone");
    }
    Ok(())
}

fn matches(pattern: &str, name: &str) -> bool {
    pattern.is_empty() || pattern.split('|').any(|p| p == "*" || p == name)
}

/// The events the runtime fires. The rest load, with a notice, and never run.
fn wired(event: Event) -> bool {
    matches!(
        event,
        Event::SessionStart
            | Event::SessionEnd
            | Event::UserPromptSubmit
            | Event::UserPromptExpansion
            | Event::PreToolUse
            | Event::PermissionRequest
            | Event::PermissionDenied
            | Event::PostToolUse
            | Event::PostToolUseFailure
            | Event::PostToolBatch
            | Event::Stop
            | Event::StopFailure
            | Event::SubagentStart
            | Event::SubagentStop
            | Event::TaskCreated
            | Event::TaskCompleted
            | Event::InstructionsLoaded
            | Event::PreCompact
            | Event::PostCompact
            | Event::PreModelSwitch
            | Event::PostModelSwitch
    )
}

/// Claude Code ignores the matcher of the other events, so a group with one still runs.
fn takes_matcher(event: Event) -> bool {
    !matches!(
        event,
        Event::UserPromptSubmit
            | Event::Stop
            | Event::PostToolBatch
            | Event::TaskCreated
            | Event::TaskCompleted
    )
}

/// Events whose plain-text stdout is meant for bhai: instructions for the summary, or
/// context for the next request.
fn plain(event: Event) -> bool {
    matches!(event, Event::PreCompact | Event::PostModelSwitch)
}

/// Where Claude Code runs prompt and agent handlers.
fn judges(event: Event) -> bool {
    matches!(
        event,
        Event::PermissionDenied
            | Event::PostToolBatch
            | Event::PostToolUse
            | Event::PostToolUseFailure
            | Event::PreToolUse
            | Event::Stop
            | Event::SubagentStop
            | Event::TaskCompleted
            | Event::TaskCreated
            | Event::TeammateIdle
            | Event::UserPromptExpansion
            | Event::UserPromptSubmit
    )
}

/// Exit code 2 and `decision: "block"` decide these; PermissionRequest decides only
/// through its `decision` object.
fn blocks(event: Event) -> bool {
    matches!(
        event,
        Event::PreToolUse
            | Event::PostToolBatch
            | Event::UserPromptSubmit
            | Event::UserPromptExpansion
            | Event::Stop
            | Event::SubagentStop
            | Event::TaskCreated
            | Event::TaskCompleted
            | Event::TeammateIdle
            | Event::ConfigChange
            | Event::PreCompact
            | Event::PreModelSwitch
    )
}

/// Where `continue: false` refuses what the event asks for. Claude Code discards it on
/// the rest, and on a stop it means the opposite of carrying on.
fn halt_blocks(event: Event) -> bool {
    blocks(event)
        && !matches!(
            event,
            Event::Stop
                | Event::SubagentStop
                | Event::TaskCreated
                | Event::TaskCompleted
                | Event::ConfigChange
                | Event::PreCompact
                | Event::PreModelSwitch
        )
}

fn apply(event: Event, value: &Value, outcome: &mut Outcome) {
    let reason = || {
        value
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("Blocked by a lifecycle hook")
            .to_string()
    };
    let halted = value.get("continue") == Some(&json!(false));
    if halted {
        outcome.halt = Some(
            value
                .get("stopReason")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(reason),
        );
    }
    let refuses = halted && halt_blocks(event);
    if blocks(event) && (refuses || value.get("decision").and_then(Value::as_str) == Some("block"))
    {
        outcome.blocked = Some(match refuses {
            true => outcome.halt.clone().unwrap_or_else(reason),
            false => reason(),
        });
    }
    let Some(specific) = value.get("hookSpecificOutput") else {
        return;
    };
    if specific.get("hookEventName") != Some(&json!(event)) {
        outcome
            .notices
            .push("hookSpecificOutput event does not match the fired event".into());
        return;
    }
    if let Some(context) = specific.get("additionalContext").and_then(Value::as_str) {
        outcome.context.push(context.to_string());
    }
    if matches!(event, Event::SessionStart | Event::UserPromptSubmit)
        && let Some(title) = specific.get("sessionTitle").and_then(Value::as_str)
        && !title.trim().is_empty()
    {
        outcome.title = Some(title.trim().to_string());
    }
    if event == Event::PermissionDenied && specific.get("retry") == Some(&json!(true)) {
        outcome.retry = true;
    }
    if event == Event::PermissionRequest
        && let Some(decision) = specific.get("decision")
    {
        match decision.get("behavior").and_then(Value::as_str) {
            Some("deny") => {
                outcome.blocked = Some(
                    decision
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Denied by a lifecycle hook")
                        .to_string(),
                );
                if decision.get("interrupt") == Some(&json!(true)) {
                    outcome.halt = outcome.blocked.clone();
                }
            }
            Some("allow") => outcome
                .notices
                .push("hook allow does not override bhai's permission policy".into()),
            _ => {}
        }
    }
    if matches!(event, Event::PreToolUse | Event::PreModelSwitch) {
        let why = |or: &str| {
            specific
                .get("permissionDecisionReason")
                .and_then(Value::as_str)
                .unwrap_or(or)
                .to_string()
        };
        match specific.get("permissionDecision").and_then(Value::as_str) {
            Some("deny") => outcome.blocked = Some(why("Denied by a lifecycle hook")),
            // bhai has no prompt to confirm a switch on, so as on Claude Code's other
            // surfaces an ask refuses it; a deny's reason still wins.
            Some("ask") if event == Event::PreModelSwitch => {
                outcome
                    .blocked
                    .get_or_insert_with(|| why("a PreModelSwitch hook asked to confirm"));
            }
            Some("ask") => outcome.ask = true,
            Some("allow") if event == Event::PreToolUse => outcome
                .notices
                .push("hook allow does not override bhai's permission policy".into()),
            _ => {}
        }
    }
    if event == Event::PreToolUse
        && let Some(updated) = specific.get("updatedInput")
    {
        if updated.is_object() {
            outcome.updated_input = Some(updated.clone());
        } else {
            outcome
                .notices
                .push("hook updatedInput must be an object".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hooks(command: &str) -> Hooks {
        Hooks { settings: vec![serde_json::from_value(json!({"hooks":{"PreToolUse":[{"matcher":"bash","hooks":[{"type":"command","command":command,"timeout":1}]}]}})).unwrap()], cwd: std::env::temp_dir(), mode: None }
    }

    #[test]
    fn matchers_are_explicit() {
        assert!(matches("bash|edit", "edit"));
        assert!(matches("*", "read"));
        assert!(!matches("bash", "bash_extra"));
        assert!(validate_matcher("Bash|Edit").is_ok());
        assert!(validate_matcher(".*").is_err());
        assert!(validate_matcher("[a-z]+").is_err());
    }

    #[test]
    fn unknown_handlers_and_events_are_errors() {
        assert!(serde_json::from_value::<Settings>(json!({"hooks":{"Typo":[]}})).is_err());
        assert!(serde_json::from_value::<Handler>(json!({"type":"script","prompt":"ok"})).is_err());
        assert!(
            serde_json::from_value::<Handler>(json!({"type":"prompt","prompt":"ok","command":"x"}))
                .is_err()
        );
    }

    /// Answers every prompt and agent with `answer` and every MCP tool with `mcp`, and
    /// records what it was asked. With `inner`, each question fires that engine's Stop.
    #[derive(Default)]
    struct Fake {
        answer: String,
        mcp: (String, bool),
        asked: std::sync::Mutex<Vec<(String, Option<String>, String)>>,
        inner: Option<Hooks>,
    }

    impl Fake {
        fn answering(answer: &str) -> Arc<Self> {
            Arc::new(Self {
                answer: answer.into(),
                ..Self::default()
            })
        }

        fn record(&self, kind: &str, model: Option<&str>, text: String) {
            self.asked
                .lock()
                .unwrap()
                .push((kind.into(), model.map(str::to_string), text));
        }

        fn asked(&self) -> Vec<(String, Option<String>, String)> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl Runtime for Fake {
        fn ask<'a>(
            &'a self,
            model: Option<&'a str>,
            instructions: &'a str,
            text: &'a str,
        ) -> futures_util::future::BoxFuture<'a, Result<String>> {
            Box::pin(async move {
                assert_eq!(instructions, PROMPT_INSTRUCTIONS);
                self.record("prompt", model, text.into());
                if let Some(inner) = &self.inner {
                    assert_eq!(
                        inner.fire(Event::Stop, "", json!({})).await,
                        Outcome::default()
                    );
                }
                Ok(self.answer.clone())
            })
        }

        fn verify<'a>(
            &'a self,
            model: Option<&'a str>,
            instructions: &'a str,
            text: &'a str,
            turns: usize,
        ) -> futures_util::future::BoxFuture<'a, Result<String>> {
            Box::pin(async move {
                assert_eq!(instructions, AGENT_INSTRUCTIONS);
                assert_eq!(turns, AGENT_TURNS);
                self.record("agent", model, text.into());
                Ok(self.answer.clone())
            })
        }

        fn mcp<'a>(
            &'a self,
            name: &'a str,
            input: Value,
        ) -> futures_util::future::BoxFuture<'a, (String, bool)> {
            Box::pin(async move {
                self.record("mcp", None, format!("{name} {input}"));
                self.mcp.clone()
            })
        }
    }

    fn configured(event: &str, handler: Value) -> Hooks {
        Hooks {
            settings: vec![
                serde_json::from_value(json!({"hooks":{event:[{"hooks":[handler]}]}})).unwrap(),
            ],
            cwd: std::env::temp_dir(),
            mode: None,
        }
    }

    async fn fired(engine: &Hooks, runtime: Arc<Fake>, event: Event, input: Value) -> Outcome {
        let scope = Scope {
            runtime: Some(Backends(runtime)),
            ..Scope::default()
        };
        scope.run(engine.fire(event, "bash", input)).await
    }

    #[tokio::test]
    async fn prompt_and_agent_handlers_load_only_where_claude_code_runs_them() {
        let dir = crate::tools::temp_dir();
        let home = dir.join("home");
        std::fs::create_dir_all(home.join(".config/bhai")).unwrap();
        let load = |hooks: Value| {
            let home = home.clone();
            let dir = dir.clone();
            async move {
                std::fs::write(
                    home.join(".config/bhai/hooks.json"),
                    serde_json::to_vec(&json!({ "hooks": hooks })).unwrap(),
                )
                .unwrap();
                Hooks::load(Some(&home), &dir, false).await
            }
        };
        let prompt = json!({"type":"prompt","prompt":"check"});
        let agent = json!({"type":"agent","prompt":"check"});
        let mcp = json!({"type":"mcp_tool","server":"s","tool":"t"});
        for hooks in [
            json!({"Stop":[{"hooks":[prompt, agent]}]}),
            json!({"PermissionRequest":[{"hooks":[prompt]}]}),
            json!({"SessionStart":[{"hooks":[mcp]}]}),
        ] {
            let (engine, notices) = load(hooks.clone()).await;
            assert!(notices.is_empty(), "{hooks}: {notices:?}");
            assert_eq!(engine.settings.len(), 1);
        }
        for hooks in [
            json!({"SessionStart":[{"hooks":[prompt]}]}),
            json!({"PreCompact":[{"hooks":[agent]}]}),
            json!({"PermissionRequest":[{"hooks":[agent]}]}),
            json!({"Setup":[{"hooks":[mcp]}]}),
            json!({"Stop":[{"hooks":[{"type":"prompt","prompt":" "}]}]}),
            json!({"Stop":[{"hooks":[{"type":"mcp_tool","server":"","tool":"t"}]}]}),
        ] {
            let (engine, notices) = load(hooks.clone()).await;
            assert!(engine.settings.is_empty(), "{hooks}");
            assert_eq!(notices.len(), 1, "{hooks}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prompts_get_their_arguments_and_tools_their_fields() {
        let input = json!({"tool_input": {"file_path": "a.rs", "n": 2}, "list": ["x"]});
        assert_eq!(
            render("check $ARGUMENTS for \\$1.00", &json!({"a": 1})),
            "check {\"a\":1} for $1.00"
        );
        assert_eq!(render("$5 left", &json!({})), "$5 left\n\nHook input:\n{}");
        assert_eq!(
            substitute(
                &json!({"path": "${tool_input.file_path}", "nested": ["n=${tool_input.n}"],
                    "first": "${list.0}", "missing": "<${nope.x}>", "count": 3}),
                &input
            ),
            json!({"path": "a.rs", "nested": ["n=2"], "first": "x", "missing": "<>", "count": 3})
        );
    }

    #[tokio::test]
    async fn a_prompt_refusal_is_the_events_own_block() {
        let refuse = r#"Sure. {"ok": false, "reason": "tests fail"}"#;
        let stop = configured(
            "Stop",
            json!({"type":"prompt","prompt":"done? $ARGUMENTS","model":"small"}),
        );
        let fake = Fake::answering(refuse);
        let result = fired(&stop, fake.clone(), Event::Stop, json!({"x": 1})).await;
        assert_eq!(result.blocked.as_deref(), Some("tests fail"));
        assert!(result.halt.is_none());
        let asked = fake.asked();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].1.as_deref(), Some("small"));
        assert!(
            asked[0].2.starts_with("done? {")
                && asked[0].2.contains("\"hook_event_name\":\"Stop\"")
        );
        // A condition that can never hold lets the stop through.
        let never = Fake::answering(r#"{"ok": false, "reason": "no", "impossible": true}"#);
        assert_eq!(
            fired(&stop, never, Event::Stop, json!({})).await,
            Outcome::default()
        );
        assert_eq!(
            fired(
                &stop,
                Fake::answering(r#"{"ok": true}"#),
                Event::Stop,
                json!({})
            )
            .await,
            Outcome::default()
        );

        let tool = configured("PreToolUse", json!({"type":"prompt","prompt":"safe?"}));
        let result = fired(&tool, Fake::answering(refuse), Event::PreToolUse, json!({})).await;
        assert_eq!(result.blocked.as_deref(), Some("tests fail"));
        assert_eq!(result.halt.as_deref(), Some("tests fail"));
        let tool = configured(
            "PreToolUse",
            json!({"type":"prompt","prompt":"safe?","continueOnBlock":true}),
        );
        let result = fired(&tool, Fake::answering(refuse), Event::PreToolUse, json!({})).await;
        assert!(result.blocked.is_some() && result.halt.is_none());
        let after = configured(
            "PostToolUseFailure",
            json!({"type":"prompt","prompt":"why?"}),
        );
        let result = fired(
            &after,
            Fake::answering(refuse),
            Event::PostToolUseFailure,
            json!({}),
        )
        .await;
        assert_eq!(result.context, ["tests fail"]);
        assert!(result.blocked.is_none() && result.halt.is_none());
    }

    #[tokio::test]
    async fn an_agent_refusal_carries_on_and_ignores_impossible() {
        let agent = configured("PreToolUse", json!({"type":"agent","prompt":"verify"}));
        let fake = Fake::answering(r#"{"ok": false, "reason": "unsafe"}"#);
        let result = fired(&agent, fake.clone(), Event::PreToolUse, json!({})).await;
        assert_eq!(result.blocked.as_deref(), Some("unsafe"));
        assert!(result.halt.is_none());
        assert_eq!(fake.asked()[0].0, "agent");
        let stop = configured("Stop", json!({"type":"agent","prompt":"verify"}));
        let never = Fake::answering(r#"{"ok": false, "reason": "no", "impossible": true}"#);
        assert_eq!(
            fired(&stop, never, Event::Stop, json!({}))
                .await
                .blocked
                .as_deref(),
            Some("no")
        );
        let handler: Handler =
            serde_json::from_value(json!({"type":"agent","prompt":"verify"})).unwrap();
        assert_eq!(handler.timeout(Event::Stop), Duration::from_secs(60));
        let handler: Handler =
            serde_json::from_value(json!({"type":"prompt","prompt":"verify"})).unwrap();
        assert_eq!(handler.timeout(Event::Stop), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn unanswered_or_unrunnable_verdicts_are_not_decisions() {
        let stop = configured("Stop", json!({"type":"prompt","prompt":"done?"}));
        let result = fired(&stop, Fake::answering("I think so"), Event::Stop, json!({})).await;
        assert!(result.blocked.is_none());
        assert_eq!(result.notices.len(), 1);
        let result = stop.fire(Event::Stop, "", json!({})).await;
        assert!(result.blocked.is_none());
        assert!(
            result.notices[0].contains("session model"),
            "{:?}",
            result.notices
        );
        // The permission flow is not a model's to decide, so none is asked.
        let request = configured("PermissionRequest", json!({"type":"prompt","prompt":"ok?"}));
        let fake = Fake::answering(r#"{"ok": false}"#);
        let result = fired(&request, fake.clone(), Event::PermissionRequest, json!({})).await;
        assert_eq!(result, Outcome::default());
        assert!(fake.asked().is_empty());
    }

    #[tokio::test]
    async fn an_mcp_tool_answers_as_a_command_would() {
        let engine = configured(
            "PreToolUse",
            json!({"type":"mcp_tool","server":"scan","tool":"check",
                "input":{"file":"${tool_input.file_path}"}}),
        );
        let fake = Arc::new(Fake {
            mcp: (r#"{"decision":"block","reason":"secret"}"#.into(), true),
            ..Fake::default()
        });
        let input = json!({"tool_input": {"file_path": "key.pem"}});
        let result = fired(&engine, fake.clone(), Event::PreToolUse, input.clone()).await;
        assert_eq!(result.blocked.as_deref(), Some("secret"));
        assert_eq!(fake.asked()[0].2, r#"mcp__scan__check {"file":"key.pem"}"#);
        let failed = Arc::new(Fake {
            mcp: ("Blocked by the user's permission settings".into(), false),
            ..Fake::default()
        });
        let result = fired(&engine, failed, Event::PreToolUse, input).await;
        assert!(result.blocked.is_none());
        assert_eq!(result.notices.len(), 1);
    }

    #[tokio::test]
    async fn a_handler_never_fires_hooks_itself() {
        let stop = json!({"type":"prompt","prompt":"done?"});
        let fake = Arc::new(Fake {
            answer: r#"{"ok": true}"#.into(),
            inner: Some(configured("Stop", stop.clone())),
            ..Fake::default()
        });
        let engine = configured("Stop", stop);
        assert_eq!(
            fired(&engine, fake.clone(), Event::Stop, json!({})).await,
            Outcome::default()
        );
        // The inner Stop asked nothing, so only the outer handler reached the model.
        assert_eq!(fake.asked().len(), 1);
    }

    #[test]
    fn decisions_do_not_override_policy_or_cross_events() {
        let mut result = Outcome::default();
        apply(
            Event::PreToolUse,
            &json!({"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}),
            &mut result,
        );
        assert_eq!(result.notices.len(), 1);
        apply(
            Event::PreToolUse,
            &json!({"hookSpecificOutput":{"hookEventName":"Stop","permissionDecision":"deny"}}),
            &mut result,
        );
        assert!(result.blocked.is_none());
        apply(
            Event::PostToolUse,
            &json!({"decision":"block"}),
            &mut result,
        );
        assert!(result.blocked.is_none());
    }

    #[tokio::test]
    async fn command_receives_json_and_can_deny() {
        let result = hooks("cat >/dev/null; printf '%s' '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"no\"}}'")
            .fire(Event::PreToolUse, "bash", json!({"tool_name":"bash"})).await;
        assert_eq!(result.blocked.as_deref(), Some("no"));
        assert!(result.notices.is_empty());
    }

    #[tokio::test]
    async fn exit_two_blocks_and_mismatched_tools_do_not_run() {
        let engine = hooks("cat >/dev/null; echo blocked >&2; exit 2");
        assert_eq!(
            engine
                .fire(Event::PreToolUse, "bash", json!({}))
                .await
                .blocked
                .as_deref(),
            Some("blocked")
        );
        assert_eq!(
            engine.fire(Event::PreToolUse, "read", json!({})).await,
            Outcome::default()
        );
    }

    #[tokio::test]
    async fn errors_and_timeouts_are_not_decisions() {
        let result = hooks("cat >/dev/null; printf 'invalid'")
            .fire(Event::PreToolUse, "bash", json!({}))
            .await;
        assert_eq!(result.notices.len(), 1);
        assert!(result.blocked.is_none());
        let result = hooks("exec sleep 5")
            .fire(Event::PreToolUse, "bash", json!({}))
            .await;
        assert_eq!(result.notices, ["hook timed out"]);
    }

    #[tokio::test]
    async fn http_receives_event_and_returns_context() {
        use axum::{Json, Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route("/hook", post(|Json(input): Json<Value>| async move {
            assert_eq!(input["hook_event_name"], "PreToolUse");
            assert_eq!(input["tool_name"], "bash");
            Json(json!({"hookSpecificOutput":{"hookEventName":"PreToolUse","additionalContext":"checked"}}))
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let engine = Hooks {
            settings: vec![serde_json::from_value(json!({"hooks":{"PreToolUse":[{"hooks":[{"type":"http","url":format!("http://{address}/hook")}]}]}})).unwrap()],
            cwd: std::env::temp_dir(),
            mode: None,
        };
        let result = engine
            .fire(Event::PreToolUse, "bash", json!({"tool_name":"bash"}))
            .await;
        server.abort();
        assert_eq!(result.context, ["checked"]);
        assert!(result.notices.is_empty());
    }

    #[tokio::test]
    async fn handlers_run_in_the_registry_workdir() {
        let dir = crate::tools::temp_dir();
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let engine = hooks("cat >/dev/null; printf '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"additionalContext\":\"%s\"}}' \"$PWD\"")
            .with_workdir(&dir);
        let result = engine.fire(Event::PreToolUse, "bash", json!({})).await;
        assert_eq!(result.context.len(), 1);
        assert_eq!(
            std::fs::canonicalize(&result.context[0]).unwrap(),
            std::fs::canonicalize(&dir).unwrap()
        );
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    /// Runs itself as a child, since the configured environment is set once per process.
    #[tokio::test]
    async fn commands_get_the_configured_environment() {
        const NAME: &str = "hooks::tests::commands_get_the_configured_environment";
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
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::tools::temp_dir();
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("bhai-hook-tool");
        std::fs::write(&tool, "#!/bin/sh\necho hook-tool\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::childenv::set_configured(
            crate::childenv::Extra {
                env: [("T_HOOK".to_string(), "user".to_string())].into(),
                path: vec![bin.display().to_string()],
            },
            None,
            crate::childenv::Project {
                file: dir.join("absent.toml"),
                parse: Box::new(|_| Ok(crate::childenv::Extra::default())),
                trusted: Box::new(|| None),
            },
        );
        let result = hooks("cat >/dev/null; echo \"$T_HOOK $(bhai-hook-tool) $TERM\" >&2; exit 2")
            .fire(Event::PreToolUse, "bash", json!({}))
            .await;
        assert_eq!(result.blocked.as_deref(), Some("user hook-tool dumb"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn hook_need_not_consume_stdin() {
        let result = hooks("echo denied >&2; exit 2")
            .fire(
                Event::PreToolUse,
                "bash",
                json!({"large": "x".repeat(32768)}),
            )
            .await;
        assert_eq!(result.blocked.as_deref(), Some("denied"));
        assert!(result.notices.is_empty());
    }

    fn engine(event: &str, matcher: &str, command: &str) -> Hooks {
        Hooks {
            settings: vec![serde_json::from_value(json!({"hooks":{event:[{"matcher":matcher,"hooks":[{"type":"command","command":command,"timeout":5}]}]}})).unwrap()],
            cwd: std::env::temp_dir(),
            mode: None,
        }
    }

    #[tokio::test]
    async fn input_carries_the_scope_and_the_mode() {
        let dir = crate::tools::temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("input.json");
        let engine = engine("SubagentStop", "Explore", &format!("cat > {file:?}"))
            .with_mode(crate::permissions::Mode::Auto);
        let scope = Scope {
            session_id: "s1".into(),
            transcript_path: Some("/t/s1.jsonl".into()),
            ..Scope::default()
        }
        .child("c1", "Explore", Some(Path::new("/t/s1/c1.jsonl")));
        let result = scope
            .run(engine.fire(
                Event::SubagentStop,
                "Explore",
                json!({"session_id": "other"}),
            ))
            .await;
        assert_eq!(result, Outcome::default());
        let input: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(input["session_id"], "s1");
        assert_eq!(input["transcript_path"], "/t/s1.jsonl");
        assert_eq!(input["agent_id"], "c1");
        assert_eq!(input["agent_type"], "Explore");
        assert_eq!(input["agent_transcript_path"], "/t/s1/c1.jsonl");
        assert_eq!(input["permission_mode"], "auto");
        std::fs::remove_file(&file).unwrap();
        engine.fire(Event::SubagentStop, "Plan", json!({})).await;
        assert!(!file.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn events_without_matchers_run_every_group() {
        let result = engine("Stop", "ignored", "cat >/dev/null; echo again >&2; exit 2")
            .fire(Event::Stop, "", json!({}))
            .await;
        assert_eq!(result.blocked.as_deref(), Some("again"));
    }

    #[test]
    fn stop_and_permission_decisions_have_their_own_shapes() {
        let mut result = Outcome::default();
        apply(
            Event::Stop,
            &json!({"continue": false, "stopReason": "done"}),
            &mut result,
        );
        assert_eq!(result.halt.as_deref(), Some("done"));
        assert!(result.blocked.is_none());
        let mut result = Outcome::default();
        apply(
            Event::Stop,
            &json!({"decision": "block", "reason": "tests"}),
            &mut result,
        );
        assert_eq!(result.blocked.as_deref(), Some("tests"));
        let mut result = Outcome::default();
        apply(
            Event::PermissionRequest,
            &json!({"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny","message":"no","interrupt":true}}}),
            &mut result,
        );
        assert_eq!(result.blocked.as_deref(), Some("no"));
        assert_eq!(result.halt.as_deref(), Some("no"));
        let mut result = Outcome::default();
        apply(
            Event::PermissionRequest,
            &json!({"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow","updatedInput":{"x":1}}}}),
            &mut result,
        );
        assert!(result.blocked.is_none() && result.updated_input.is_none());
        assert_eq!(result.notices.len(), 1);
        let mut result = Outcome::default();
        apply(
            Event::PermissionDenied,
            &json!({"hookSpecificOutput":{"hookEventName":"PermissionDenied","retry":true}}),
            &mut result,
        );
        assert!(result.retry);
        let mut result = Outcome::default();
        apply(
            Event::SessionStart,
            &json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"branch","sessionTitle":"auth"}}),
            &mut result,
        );
        assert_eq!(result.context, ["branch"]);
        assert_eq!(result.title.as_deref(), Some("auth"));
    }

    #[tokio::test]
    async fn exit_two_is_not_a_permission_request_decision() {
        let result = engine(
            "PermissionRequest",
            "bash",
            "cat >/dev/null; echo no >&2; exit 2",
        )
        .fire(Event::PermissionRequest, "bash", json!({}))
        .await;
        assert!(result.blocked.is_none());
        assert_eq!(result.notices.len(), 1);
    }

    #[test]
    fn session_end_gets_a_short_default_deadline() {
        let handler = |timeout: Value| -> Handler {
            serde_json::from_value(json!({"type":"command","command":"true","timeout":timeout}))
                .unwrap()
        };
        let unset = handler(Value::Null);
        assert_eq!(
            unset.timeout(Event::SessionEnd),
            Duration::from_millis(1500)
        );
        assert_eq!(unset.timeout(Event::Stop), Duration::from_secs(60));
        let long = handler(json!(600));
        assert_eq!(long.timeout(Event::SessionEnd), Duration::from_secs(60));
        assert_eq!(long.timeout(Event::Stop), Duration::from_secs(600));
        assert!(handler(json!(0)).validate(Event::Stop).is_err());
    }

    #[tokio::test]
    async fn output_is_bounded() {
        let bytes = vec![b'x'; OUTPUT_LIMIT as usize + 1];
        assert!(bounded(bytes.as_slice()).await.is_err());
    }

    #[tokio::test]
    async fn untrusted_project_configuration_is_not_read() {
        let dir = crate::tools::temp_dir();
        tokio::fs::create_dir_all(dir.join(".bhai")).await.unwrap();
        tokio::fs::write(dir.join(".bhai/hooks.json"), b"not json")
            .await
            .unwrap();
        let (engine, notices) = Hooks::load(None, &dir, false).await;
        assert!(engine.settings.is_empty());
        assert!(notices.is_empty());
        let (_, notices) = Hooks::load(None, &dir, true).await;
        assert_eq!(notices.len(), 1);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[test]
    fn a_model_switch_is_refused_by_a_deny_or_an_ask() {
        let decide = |decision: &str| {
            let mut result = Outcome::default();
            apply(
                Event::PreModelSwitch,
                &json!({"hookSpecificOutput":{"hookEventName":"PreModelSwitch","permissionDecision":decision,"permissionDecisionReason":decision}}),
                &mut result,
            );
            result
        };
        assert_eq!(decide("deny").blocked.as_deref(), Some("deny"));
        assert_eq!(decide("ask").blocked.as_deref(), Some("ask"));
        assert_eq!(decide("allow"), Outcome::default());
        let mut result = decide("ask");
        apply(
            Event::PreModelSwitch,
            &json!({"hookSpecificOutput":{"hookEventName":"PreModelSwitch","permissionDecision":"deny","permissionDecisionReason":"no"}}),
            &mut result,
        );
        assert_eq!(result.blocked.as_deref(), Some("no"));
        let mut result = Outcome::default();
        apply(
            Event::PreModelSwitch,
            &json!({"continue": false}),
            &mut result,
        );
        assert!(result.blocked.is_none());
    }

    #[tokio::test]
    async fn an_unanswered_model_switch_is_refused() {
        let engine = Hooks {
            settings: vec![serde_json::from_value(json!({"hooks":{"PreModelSwitch":[{"hooks":[{"type":"command","command":"exec sleep 5","timeout":1}]}]}})).unwrap()],
            cwd: std::env::temp_dir(),
            mode: None,
        };
        let result = engine.fire(Event::PreModelSwitch, "gpt-x", json!({})).await;
        assert!(result.blocked.is_some());
        let handler: Handler =
            serde_json::from_value(json!({"type":"command","command":"true"})).unwrap();
        assert_eq!(
            handler.timeout(Event::PreModelSwitch),
            Duration::from_secs(30)
        );
    }

    #[tokio::test]
    async fn plain_output_is_context_where_the_event_reads_it() {
        let result = engine(
            "PreCompact",
            "manual",
            "cat >/dev/null; echo keep the API names",
        )
        .fire(Event::PreCompact, "manual", json!({}))
        .await;
        assert_eq!(result.context, ["keep the API names"]);
        assert!(result.notices.is_empty());
        let result = engine(
            "PreCompact",
            "auto",
            "cat >/dev/null; echo '{\"decision\":\"block\"}'",
        )
        .fire(Event::PreCompact, "auto", json!({}))
        .await;
        assert!(result.blocked.is_some() && result.context.is_empty());
        let result = engine("PostCompact", "auto", "cat >/dev/null; echo summary seen")
            .fire(Event::PostCompact, "auto", json!({}))
            .await;
        assert_eq!(result.notices.len(), 1);
        assert!(result.context.is_empty());
    }

    #[tokio::test]
    async fn task_events_ignore_matchers_and_continue_false() {
        let engine = engine(
            "TaskCreated",
            "ignored",
            "cat >/dev/null; echo '{\"continue\":false}'",
        );
        let result = engine.fire(Event::TaskCreated, "", json!({})).await;
        assert!(result.blocked.is_none() && result.halt.is_some());
        let engine = self::engine("TaskCompleted", "ignored", "cat >/dev/null; exit 2");
        let result = engine.fire(Event::TaskCompleted, "", json!({})).await;
        assert!(result.blocked.is_some());
    }
}
