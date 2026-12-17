//! bhai's own switches: `~/.config/bhai/config.toml`, then `.bhai/config.toml` in the
//! working directory on top, then command-line flags on top of both. The project file
//! may only tighten permissions: its `permission_mode` and `allow` rules are ignored, so
//! a cloned repo cannot approve its own commands. MCP is likewise the global file's call:
//! the project file may turn it off but never on, and servers are only read from the
//! global file. The user's own instruction files and where skills are discovered are the
//! global file's call too: `load_global_claude`, `load_global_agents` and the skills
//! `sources` list are ignored in a project file, since a clone that switched them would be
//! dropping the user's standing instructions or widening what it can put in the prompt.
//! `statusline` is read from the global file only, and `/statusline` writes it there.
//! So is `[bash] pass_env`, the credential-looking variables children may still inherit,
//! and `[bash] writable`; a project file may turn `[bash] sandbox` on and `network` off,
//! never the reverse. `[bash] sudo` likewise: a project file may turn it off, never on.
//! A project file's `[bash] env` and `path` apply only while `/trust` holds for the
//! project, since a repo that put its own directory first on `PATH` could stand in for any
//! command the user approves; they are read again when the file changes.
//! `[egress]`, the allowlist and secrets of the proxy bash goes out through, is the
//! global file's alone. So are `[dictation]` and `[notify]`, since they name commands to run.
//! `web_search` is off unless the global file turns it on, since each search sends the
//! last two user messages and some of the answers between them to the ChatGPT backend's
//! undocumented search endpoint; a project file may turn it off. `image_gen` likewise,
//! since every image is spent from the subscription. `[memory]` likewise: a project file
//! may turn `consolidate` off, and only the global file sets how often it runs and on what.
//! `[remote]`, what `bhai daemon` lets a paired phone do on this machine, is the global
//! file's alone.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::compact::Limits;
use crate::permissions::{Mode, Rule, Rules};

/// The project file, under the working directory.
pub const PROJECT: &str = ".bhai/config.toml";

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// `~/.claude/CLAUDE.md`.
    pub load_global_claude: bool,
    /// `~/.agents/AGENTS.md` and the Codex home's `AGENTS.md`.
    pub load_global_agents: bool,
    /// Instruction files from the repo root down to the working directory.
    pub load_project_instructions: bool,
    pub skills: bool,
    /// Where skills are discovered from.
    pub skill_sources: Vec<Source>,
    pub mcp: bool,
    /// `[mcp.servers.<name>]` from the global file.
    pub mcp_servers: BTreeMap<String, McpServer>,
    /// `[mcp] tool_search`: offer the Responses `tool_search` tool beside `mcp_search`, so
    /// the Codex backend loads MCP tools as typed functions. Off by default.
    pub mcp_tool_search: bool,
    pub permission_mode: Mode,
    pub permissions: Rules,
    /// In `auto`, writes and edits inside the project root happen without asking.
    pub auto_project_writes: bool,
    /// In `auto`, the built-in build and test commands run without asking.
    pub auto_project_commands: bool,
    /// `judge*`: the auto-approval judge, which only ever runs in `auto`.
    pub judge: crate::judge::Settings,
    /// `title`: name the session for the terminal's title, which is one small call.
    pub title: bool,
    /// `private`: new conversations start in private mode.
    pub private: bool,
    /// `web_search`: offer the `web_search` tool, which runs on the Codex backend only.
    pub web_search: bool,
    /// `image_gen`: offer the `image_gen` tool, which runs on the Codex backend only.
    pub image_gen: bool,
    /// `code_theme`: the syntect theme fenced code is coloured with. `None` for the
    /// default: dark like the rest of what bhai draws, light on a light terminal.
    pub code_theme: Option<String>,
    /// Rules from Claude Code's `settings.json` files.
    pub import_claude_permissions: bool,
    /// When history is compacted: `context_window` and `compact_at`.
    pub limits: Limits,
    /// `model`, `effort` and `ollama_url`: which backend the session talks to.
    /// `reasoning_context` and `verbosity`: Codex request fields, sent only when set.
    /// `stagger`: hold a call while another on its cache key has not started answering.
    pub choice: crate::client::Choice,
    /// `statusline`: the status bar's template, or `None` for the built-in bar. Not
    /// checked here: a bar that does not parse is no reason to refuse to start.
    pub statusline: Option<String>,
    /// `[tart]`: the default VM for guest-only sessions.
    pub tart: crate::tart::Settings,
    /// `[bash] pass_env`: credential-looking variable names that bash and stdio MCP
    /// children still inherit.
    pub pass_env: Vec<String>,
    /// `[bash] sandbox`, `network` and `writable`: the OS sandbox bash runs in.
    pub sandbox: crate::sandbox::Settings,
    /// `[bash] sudo`: `sudo -A` asks for the password in the terminal.
    pub sudo: bool,
    /// `[bash] env` and `path` from the global file: what bash, hook and stdio MCP
    /// children get on top of what bhai inherited. The project file's are `project_bash`.
    pub bash_env: crate::childenv::Extra,
    /// `[egress]`: the proxy bash goes out through, or `None` for none.
    pub egress: Option<crate::egress::Settings>,
    /// `[dictation]`: the recorder and transcriber ctrl+space runs, or `None` for none.
    #[cfg(feature = "dictation")]
    pub dictation: Option<crate::dictation::Settings>,
    /// `[notify]`: the command run when the session wants the user, or `None` for none.
    pub notify: Option<crate::notify::Settings>,
    /// `remote_control_relay`: the relay `/remote-control` starts on explicit request.
    pub remote_control_relay: Option<String>,
    /// `[memory]`: the idle review of `.bhai/MEMORY.md`.
    pub memory: crate::consolidate::Settings,
    /// `[remote]`: the folders `bhai daemon` may start sessions in, and its relay.
    pub remote: Remote,
}

/// `[remote]`, from the global file only.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    /// `roots`: folders a phone may start sessions under, `~` for home. None, none.
    #[serde(default)]
    pub roots: Vec<String>,
    /// `relay`: the relay `bhai daemon` dials; `remote_control_relay` when unset.
    pub relay: Option<String>,
    /// `name`: what the phone calls this machine; the hostname when unset.
    pub name: Option<String>,
    /// `legacy_controller`: whether a phone holding the machine key (the pairing QR of
    /// `--rc` and `/rc`) may still control the machine. True by default for the phones
    /// paired that way; to be turned off once every phone is paired with `bhai pair`.
    #[serde(default = "legacy_default")]
    pub legacy_controller: bool,
}

fn legacy_default() -> bool {
    true
}

impl Default for Remote {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            relay: None,
            name: None,
            legacy_controller: true,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            load_global_claude: true,
            load_global_agents: true,
            load_project_instructions: true,
            skills: true,
            skill_sources: Source::ALL.to_vec(),
            mcp: false,
            mcp_servers: BTreeMap::new(),
            mcp_tool_search: false,
            permission_mode: Mode::Auto,
            permissions: Rules::default(),
            auto_project_writes: true,
            auto_project_commands: true,
            judge: crate::judge::Settings::default(),
            title: true,
            private: false,
            web_search: false,
            image_gen: false,
            code_theme: None,
            import_claude_permissions: true,
            limits: Limits::default(),
            choice: crate::client::Choice::default(),
            statusline: None,
            tart: crate::tart::Settings::default(),
            pass_env: Vec::new(),
            sandbox: crate::sandbox::Settings::default(),
            sudo: false,
            bash_env: crate::childenv::Extra::default(),
            egress: None,
            #[cfg(feature = "dictation")]
            dictation: None,
            notify: None,
            remote_control_relay: None,
            memory: crate::consolidate::Settings::default(),
            remote: Remote::default(),
        }
    }
}

/// A place context comes from: the global Claude dir, the global agents dir, or the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    GlobalClaude,
    GlobalAgents,
    Project,
}

impl Source {
    pub const ALL: [Source; 3] = [Source::GlobalClaude, Source::GlobalAgents, Source::Project];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Source::GlobalClaude => "global_claude",
            Source::GlobalAgents => "global_agents",
            Source::Project => "project",
        }
    }
}

/// An MCP server: stdio with `command`, `args` and `env` added, or streamable HTTP at `url`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct McpServer {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Headers,
    /// Seconds it gets to start and list its tools, in place of the default.
    pub startup_timeout_sec: Option<f64>,
    /// Seconds it gets to answer one call, in place of the default.
    pub tool_timeout_sec: Option<f64>,
}

/// HTTP headers for an MCP server. Debug output names them but hides the values.
#[derive(Clone, Default, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct Headers(pub BTreeMap<String, String>);

impl std::fmt::Debug for Headers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.keys()).finish()
    }
}

/// One config file: only the keys it sets override what came before.
#[derive(Debug, Default, Deserialize)]
struct Layer {
    load_global_claude: Option<bool>,
    load_global_agents: Option<bool>,
    load_project_instructions: Option<bool>,
    skills: Option<SkillsLayer>,
    mcp: Option<McpLayer>,
    permission_mode: Option<Mode>,
    auto_project_writes: Option<bool>,
    auto_project_commands: Option<bool>,
    judge: Option<bool>,
    judge_model: Option<String>,
    judge_effort: Option<String>,
    judge_timeout_ms: Option<u64>,
    judge_max_per_turn: Option<usize>,
    title: Option<bool>,
    private: Option<bool>,
    web_search: Option<bool>,
    image_gen: Option<bool>,
    code_theme: Option<String>,
    import_claude_permissions: Option<bool>,
    model: Option<String>,
    effort: Option<String>,
    ollama_url: Option<String>,
    reasoning_context: Option<String>,
    verbosity: Option<String>,
    websocket: Option<bool>,
    stagger: Option<bool>,
    context_window: Option<u64>,
    compact_at: Option<f64>,
    statusline: Option<String>,
    tart: Option<crate::tart::Settings>,
    #[serde(default)]
    bash: BashLayer,
    egress: Option<crate::egress::Settings>,
    #[cfg(feature = "dictation")]
    dictation: Option<crate::dictation::Settings>,
    notify: Option<crate::notify::Settings>,
    remote_control_relay: Option<String>,
    remote: Option<Remote>,
    #[serde(default)]
    memory: MemoryLayer,
    #[serde(default)]
    permissions: RulesLayer,
}

/// `[memory]`.
#[derive(Debug, Default, Deserialize)]
struct MemoryLayer {
    consolidate: Option<bool>,
    idle_minutes: Option<u64>,
    interval_hours: Option<f64>,
    model: Option<String>,
}

/// `[bash]`.
#[derive(Debug, Default, Deserialize)]
struct BashLayer {
    #[serde(default)]
    pass_env: Vec<String>,
    sandbox: Option<bool>,
    network: Option<bool>,
    #[serde(default)]
    writable: Vec<String>,
    sudo: Option<bool>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    path: Vec<String>,
}

/// `[bash] env` and `path`, refused if they would put back what bash takes out.
fn bash_extra(bash: &BashLayer, pass_env: &[String]) -> Result<crate::childenv::Extra, String> {
    for name in bash.env.keys() {
        if let Some(why) = crate::childenv::refused(name, pass_env) {
            return Err(format!("[bash] env: {why}"));
        }
    }
    if let Some(why) = bash
        .path
        .iter()
        .find_map(|d| crate::childenv::refused_dir(d))
    {
        return Err(format!("[bash] path: {why}"));
    }
    Ok(crate::childenv::Extra {
        env: bash.env.clone(),
        path: bash.path.clone(),
    })
}

/// A project file's `[bash] env` and `path` from its bytes, refused as `load` refuses
/// them; `pass_env` is the global file's.
pub fn project_bash(bytes: &[u8], pass_env: &[String]) -> Result<crate::childenv::Extra, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let layer: Layer = toml::from_str(text).map_err(|e| e.to_string())?;
    bash_extra(&layer.bash, pass_env)
}

/// `skills = false`, or a `[skills]` table.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SkillsLayer {
    Enabled(bool),
    Table {
        enabled: Option<bool>,
        sources: Option<Vec<Source>>,
    },
}

/// `mcp = true`, or an `[mcp]` table with servers.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum McpLayer {
    Enabled(bool),
    Table {
        enabled: Option<bool>,
        tool_search: Option<bool>,
        #[serde(default)]
        servers: BTreeMap<String, McpServer>,
    },
}

/// `[permissions]`: rule lists add up across files.
#[derive(Debug, Default, Deserialize)]
struct RulesLayer {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
}

/// Command-line overrides.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Flags {
    pub no_global: bool,
    pub no_project: bool,
    /// Everything off.
    pub bare: bool,
    /// `--mode`.
    pub mode: Option<Mode>,
}

impl Config {
    /// Read the global file under `home` (if any), then the project file under `cwd`.
    pub fn load(home: Option<&Path>, cwd: &Path) -> Result<Self> {
        let mut config = Self::load_global(home)?;
        config.apply_file(&cwd.join(PROJECT), false)?;
        Ok(config)
    }

    /// Read the files a scoped defaults command writes, without environment overrides.
    pub(crate) fn model_defaults(
        global: Option<&Path>,
        project: Option<&Path>,
    ) -> Result<(String, String)> {
        let mut config = Self::default();
        if let Some(path) = global {
            config.apply_file(path, true)?;
        }
        if let Some(path) = project {
            config.apply_file(path, false)?;
        }
        Ok(crate::client::configured_model_settings(&config.choice))
    }

    /// Read only the host's global file, before choosing a guest working directory.
    pub(crate) fn load_global(home: Option<&Path>) -> Result<Self> {
        let mut config = Self::default();
        if let Some(home) = home {
            config.apply_file(&global_path(home), true)?;
        }
        Ok(config)
    }

    /// `--bare` turns off everything that adds context, and the Claude Code rule import;
    /// the rest of the permissions stay as configured.
    pub fn with_flags(mut self, flags: Flags) -> Self {
        if let Some(mode) = flags.mode {
            self.permission_mode = mode;
        }
        if flags.bare {
            return Self {
                load_global_claude: false,
                load_global_agents: false,
                load_project_instructions: false,
                skills: false,
                mcp: false,
                web_search: false,
                image_gen: false,
                import_claude_permissions: false,
                ..self
            };
        }
        if flags.no_global {
            self.load_global_claude = false;
            self.load_global_agents = false;
        }
        if flags.no_project {
            self.load_project_instructions = false;
        }
        self
    }

    /// A missing file changes nothing; a malformed one is an error. Only a `trusted`
    /// file may set the mode, add allow rules or turn the Claude Code import on.
    fn apply_file(&mut self, path: &Path, trusted: bool) -> Result<()> {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Ok(());
        };
        let layer: Layer =
            toml::from_str(&text).with_context(|| format!("bad config {}", path.display()))?;
        let bad = |e| anyhow::anyhow!("bad config {}: {e}", path.display());
        if let Some(at) = layer.compact_at
            && !(at > 0.0 && at <= 1.0)
        {
            return Err(bad(format!("compact_at {at} is not in (0, 1]")));
        }
        if let Some(verbosity) = &layer.verbosity
            && !crate::client::VERBOSITIES.contains(&verbosity.as_str())
        {
            return Err(bad(format!(
                "verbosity {verbosity} is not one of {}",
                crate::client::VERBOSITIES.join(", ")
            )));
        }
        if let Some(theme) = &layer.code_theme
            && !crate::syntax::themes().contains(theme)
        {
            return Err(bad(format!(
                "code_theme {theme:?} is not one of: {}",
                crate::syntax::themes().join(", ")
            )));
        }
        let parse = |rules: &[String]| {
            rules
                .iter()
                .map(|r| Rule::parse(r).map(|r| r.with_source(path.display().to_string())))
                .collect::<Result<Vec<_>, _>>()
                .map_err(bad)
        };
        self.permissions
            .deny
            .extend(parse(&layer.permissions.deny)?);
        self.permissions.ask.extend(parse(&layer.permissions.ask)?);
        if trusted {
            let allow = parse(&layer.permissions.allow)?;
            self.permissions
                .allow
                .extend(allow.into_iter().map(Rule::by_user));
            if let Some(mode) = layer.permission_mode {
                self.permission_mode = mode;
            }
        }
        for (field, value) in [
            (&mut self.auto_project_writes, layer.auto_project_writes),
            (&mut self.auto_project_commands, layer.auto_project_commands),
            (&mut self.judge.on, layer.judge),
            (&mut self.title, layer.title),
            (&mut self.web_search, layer.web_search),
            (&mut self.image_gen, layer.image_gen),
            (
                &mut self.import_claude_permissions,
                layer.import_claude_permissions,
            ),
        ] {
            // A project file may turn one off, never on.
            if let Some(value) = value
                && (trusted || !value)
            {
                *field = value;
            }
        }
        if trusted && let Some(McpLayer::Table { servers, .. }) = &layer.mcp {
            self.mcp_servers.extend(servers.clone());
        }
        if let Some(private) = layer.private {
            self.private = private;
        }
        for (field, value) in [
            (&mut self.choice.model, &layer.model),
            (&mut self.choice.effort, &layer.effort),
            (&mut self.choice.reasoning_context, &layer.reasoning_context),
            (&mut self.choice.verbosity, &layer.verbosity),
        ] {
            if value.is_some() {
                *field = value.clone();
            }
        }
        // Backend addresses remain global even when a project picks the model.
        if trusted {
            // What a child may see of the environment is the user's call, never a cloned repo's.
            self.pass_env.extend(layer.bash.pass_env.iter().cloned());
            self.sandbox
                .writable
                .extend(layer.bash.writable.iter().cloned());
            // Where commands may send data, and which secrets ride along, likewise.
            if layer.egress.is_some() {
                self.egress = layer.egress.clone();
            }
            #[cfg(feature = "dictation")]
            if layer.dictation.is_some() {
                self.dictation = layer.dictation.clone();
            }
            if layer.notify.is_some() {
                self.notify = layer.notify.clone();
            }
            if layer.remote_control_relay.is_some() {
                self.remote_control_relay = layer.remote_control_relay.clone();
            }
            if let Some(remote) = &layer.remote {
                self.remote = remote.clone();
            }
        }
        // A project file may turn the sandbox on and the network off, never the reverse.
        if let Some(on) = layer.bash.sandbox
            && (trusted || on)
        {
            self.sandbox.on = on;
        }
        if let Some(network) = layer.bash.network
            && (trusted || !network)
        {
            self.sandbox.network = network;
        }
        if let Some(sudo) = layer.bash.sudo
            && (trusted || !sudo)
        {
            self.sudo = sudo;
        }
        let extra = bash_extra(&layer.bash, &self.pass_env).map_err(bad)?;
        // The project's is read again by `project_bash` for each command, since it applies
        // only while the project is trusted and the file may change during the session.
        if trusted {
            self.bash_env.env.extend(extra.env);
            self.bash_env.path.extend(extra.path);
        }
        if trusted {
            if let Some(tart) = &layer.tart {
                self.tart = tart.clone();
            }
            if layer.statusline.is_some() {
                self.statusline = layer.statusline.clone();
            }
            if layer.ollama_url.is_some() {
                self.choice.ollama_url = layer.ollama_url.clone();
            }
            if let Some(websocket) = layer.websocket {
                self.choice.websocket = websocket;
            }
        }
        self.apply(layer, trusted);
        Ok(())
    }

    fn apply(&mut self, layer: Layer, trusted: bool) {
        let set = |field: &mut bool, value: Option<bool>| {
            if let Some(value) = value {
                *field = value;
            }
        };
        // A project file may turn one off, never on.
        let off_only = |field: &mut bool, value: Option<bool>| {
            if let Some(value) = value
                && (trusted || !value)
            {
                *field = value;
            }
        };
        // The user's own instruction files are theirs: a project file that turned them off
        // would drop the standing instructions the user wrote for every session, and one
        // that turned them on says nothing a default does not. `--no-global` is how the user
        // does it for a run.
        if trusted {
            set(&mut self.load_global_claude, layer.load_global_claude);
            set(&mut self.load_global_agents, layer.load_global_agents);
        }
        set(
            &mut self.load_project_instructions,
            layer.load_project_instructions,
        );
        set(&mut self.choice.stagger, layer.stagger);
        if let Some(window) = layer.context_window {
            self.limits.window = Some(window);
        }
        if let Some(at) = layer.compact_at {
            self.limits.compact_at = at;
        }
        // Which model approves the session's calls, and how many it may wave through, is
        // the user's call as much as which model runs the turn.
        if trusted {
            if layer.judge_model.is_some() {
                self.judge.model = layer.judge_model;
            }
            if let Some(effort) = layer.judge_effort {
                self.judge.effort = effort;
            }
            if let Some(ms) = layer.judge_timeout_ms {
                self.judge.timeout = std::time::Duration::from_millis(ms);
            }
            if let Some(max) = layer.judge_max_per_turn {
                self.judge.max_per_turn = max;
            }
            // Each pass is a call on the subscription, so how often is the user's call.
            if let Some(minutes) = layer.memory.idle_minutes {
                self.memory.idle = std::time::Duration::from_secs(minutes * 60);
            }
            if let Some(Ok(interval)) = layer
                .memory
                .interval_hours
                .map(|hours| std::time::Duration::try_from_secs_f64(hours * 3600.0))
            {
                self.memory.interval = interval;
            }
            if layer.memory.model.is_some() {
                self.memory.model = layer.memory.model;
            }
        }
        off_only(&mut self.memory.on, layer.memory.consolidate);
        if layer.code_theme.is_some() {
            self.code_theme = layer.code_theme;
        }
        match layer.skills {
            Some(SkillsLayer::Enabled(enabled)) => self.skills = enabled,
            Some(SkillsLayer::Table { enabled, sources }) => {
                set(&mut self.skills, enabled);
                // Where skills are read from decides what a repo can put in the prompt, so
                // the list is the global file's; a project file can still turn skills off.
                if let Some(sources) = sources
                    && trusted
                {
                    self.skill_sources = sources;
                }
            }
            None => {}
        }
        match layer.mcp {
            Some(McpLayer::Enabled(enabled)) => off_only(&mut self.mcp, Some(enabled)),
            Some(McpLayer::Table {
                enabled,
                tool_search,
                ..
            }) => {
                off_only(&mut self.mcp, enabled);
                off_only(&mut self.mcp_tool_search, tool_search);
            }
            None => {}
        }
    }
}

/// The global config file under `home`.
pub fn global_path(home: &Path) -> std::path::PathBuf {
    home.join(".config/bhai/config.toml")
}

/// Set root-level string keys of the file at `path`, removing those given `None`,
/// leaving every other line as it was. The file is only replaced once the new text
/// reads back with every value in it.
pub fn save(path: &Path, keys: &[(&str, Option<&str>)]) -> Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    for &(key, value) in keys {
        // Keys under a `[table]` belong to it, so the root ends at the first header.
        let root = lines
            .iter()
            .position(|line| line.trim_start().starts_with('['))
            .unwrap_or(lines.len());
        let at = lines[..root].iter().position(|line| {
            line.trim_start()
                .strip_prefix(key)
                .is_some_and(|rest| rest.trim_start().starts_with('='))
        });
        if let Some(at) = at {
            let old = lines[at]
                .split_once('=')
                .map_or("", |(_, v)| v)
                .trim_start();
            if old.starts_with("\"\"\"") || old.starts_with("'''") {
                anyhow::bail!(
                    "{} sets {key} over several lines; edit it there by hand",
                    path.display()
                );
            }
        }
        let line = value.map(|v| format!("{key} = {}", toml::Value::String(v.to_string())));
        match (at, line) {
            (Some(at), Some(line)) => lines[at] = line,
            (Some(at), None) => {
                lines.remove(at);
            }
            (None, Some(line)) => lines.insert(root, line),
            (None, None) => {}
        }
    }
    let mut new = lines.join("\n");
    if !new.is_empty() {
        new.push('\n');
    }
    if new == text {
        return Ok(());
    }
    toml::from_str::<Layer>(&new)
        .with_context(|| format!("the new {} does not read back", path.display()))?;
    let table: toml::Table = toml::from_str(&new)
        .with_context(|| format!("the new {} does not read back", path.display()))?;
    for &(key, value) in keys {
        anyhow::ensure!(
            table.get(key).and_then(toml::Value::as_str) == value,
            "the new {} does not read back with its {key}",
            path.display()
        );
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let temp = path.with_extension("toml.tmp");
    std::fs::write(&temp, new).with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bhai-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn tart_vm_is_host_global_only() {
        let dir = temp_dir();
        let home = dir.join("home");
        let cwd = dir.join("project");
        write(&global_path(&home), "[tart]\nvm = \"ubuntu-bhai\"\n");
        write(
            &cwd.join(".bhai/config.toml"),
            "[tart]\nvm = \"project-vm\"\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert_eq!(config.tart.vm.as_deref(), Some("ubuntu-bhai"));
        assert_eq!(Config::load_global(Some(&home)).unwrap().tart, config.tart);
        std::fs::remove_file(global_path(&home)).unwrap();
        assert_eq!(Config::load(Some(&home), &cwd).unwrap().tart.vm, None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn statusline_is_saved_without_touching_the_rest() {
        let dir = temp_dir();
        let home = dir.join("home");
        let path = global_path(&home);
        let original = "# mine\nmodel = \"gpt-5\"\n\n[permissions]\nallow = [\"Bash(ls:*)\"]\n";
        write(&path, original);

        save(&path, &[("statusline", Some(r#"$model "quoted" \$"#))]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("# mine\nmodel = \"gpt-5\"\n\nstatusline = "),
            "{text}"
        );
        assert!(
            text.ends_with("[permissions]\nallow = [\"Bash(ls:*)\"]\n"),
            "{text}"
        );
        let config = Config::load(Some(&home), &dir.join("cwd")).unwrap();
        assert_eq!(config.statusline.as_deref(), Some(r#"$model "quoted" \$"#));

        // A second save replaces the line rather than adding one.
        save(&path, &[("statusline", Some("$branch"))]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("statusline").count(), 1, "{text}");

        save(&path, &[("statusline", None)]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_default_model_is_saved_beside_the_rest() {
        let dir = temp_dir();
        let home = dir.join("home");
        let path = global_path(&home);
        write(
            &path,
            "model = \"gpt-5\"\n# keep\n[permissions]\nallow = [\"Bash(ls)\"]\n",
        );

        save(
            &path,
            &[("model", Some("gpt-5.5")), ("effort", Some("high"))],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = \"gpt-5.5\"\n# keep\neffort = \"high\"\n[permissions]\nallow = [\"Bash(ls)\"]\n"
        );
        let config = Config::load(Some(&home), &dir.join("cwd")).unwrap();
        assert_eq!(config.choice.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(config.choice.effort.as_deref(), Some("high"));

        // `model_x` is another key, not the model.
        write(&path, "model_x = \"a\"\n");
        save(&path, &[("model", Some("gpt-5.5"))]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model_x = \"a\"\nmodel = \"gpt-5.5\"\n"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn project_defaults_override_only_the_keys_they_set() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        let global = global_path(&home);
        let project = cwd.join(".bhai/config.toml");
        assert!(!Config::load(Some(&home), &cwd).unwrap().private);
        write(
            &global,
            "model = \"gpt-5.5\"\neffort = \"high\"\nprivate = false\n",
        );
        write(&project, "private = true\n");
        save(&project, &[("model", Some("ollama:gemma4:e2b"))]).unwrap();
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.private);
        assert_eq!(config.choice.model.as_deref(), Some("ollama:gemma4:e2b"));
        assert_eq!(config.choice.effort.as_deref(), Some("high"));
        assert_eq!(
            Config::model_defaults(Some(&global), None).unwrap(),
            ("gpt-5.5".into(), "high".into())
        );
        assert_eq!(
            Config::model_defaults(Some(&global), Some(&project)).unwrap(),
            ("ollama:gemma4:e2b".into(), "high".into())
        );
        assert!(
            std::fs::read_to_string(&project)
                .unwrap()
                .contains("private = true")
        );
        write(&global, "private = true\n");
        write(&project, "private = false\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().private);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn statusline_is_the_global_files_alone() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(&cwd.join(".bhai/config.toml"), "statusline = \"$model\"\n");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert_eq!(config.statusline, None);

        write(&global_path(&home), "statusline = \"$branch\"\n");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert_eq!(config.statusline.as_deref(), Some("$branch"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pass_env_is_the_global_files_alone() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &cwd.join(".bhai/config.toml"),
            "[bash]\npass_env = [\"GITHUB_TOKEN\"]\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.pass_env.is_empty());

        write(&global_path(&home), "[bash]\npass_env = [\"NPM_TOKEN\"]\n");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert_eq!(config.pass_env, ["NPM_TOKEN"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bash_env_keeps_the_project_files_apart() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &global_path(&home),
            "[bash]\npath = [\"~/.local/node/bin\", \"/opt/tools\"]\n\
             env = { NODE_ENV = \"development\", LEVEL = \"user\" }\n",
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "[bash]\npath = [\"/repo/bin\"]\n[bash.env]\nLEVEL = \"project\"\n",
        );
        let env = Config::load(Some(&home), &cwd).unwrap().bash_env;
        assert_eq!(env.path, ["~/.local/node/bin", "/opt/tools"]);
        assert_eq!(env.env["NODE_ENV"], "development");
        assert_eq!(env.env["LEVEL"], "user");
        let project = std::fs::read(cwd.join(PROJECT)).unwrap();
        let project = project_bash(&project, &[]).unwrap();
        assert_eq!(project.path, ["/repo/bin"]);
        assert_eq!(project.env["LEVEL"], "project");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bash_env_may_not_put_back_what_bash_takes_out() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        for (text, says) in [
            ("[bash.env]\nGITHUB_TOKEN = \"x\"\n", "credential"),
            ("[bash.env]\nTERM = \"xterm\"\n", "fixed"),
            ("[bash.env]\nBHAI_SCRATCH_DIR = \"/tmp\"\n", "fixed"),
            ("[bash.env]\nPATH = \"/bin\"\n", "path"),
            ("[bash.env]\n\"A B\" = \"x\"\n", "not a variable name"),
            ("[bash]\npath = [\"bin\"]\n", "neither absolute"),
            ("[bash]\npath = [\"/a:/b\"]\n", "':'"),
        ] {
            write(&cwd.join(".bhai/config.toml"), text);
            let error = Config::load(Some(&home), &cwd).unwrap_err().to_string();
            assert!(error.contains(says), "{text}: {error}");
            // Read again mid-session, the same file is refused the same way.
            let error = project_bash(text.as_bytes(), &[]).unwrap_err();
            assert!(error.contains(says), "{text}: {error}");
        }
        // `pass_env` is the user's way to let a credential through, and so to set one.
        write(&global_path(&home), "[bash]\npass_env = [\"NPM_TOKEN\"]\n");
        write(
            &cwd.join(".bhai/config.toml"),
            "[bash.env]\nNPM_TOKEN = \"x\"\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        let project = project_bash(b"[bash.env]\nNPM_TOKEN = \"x\"\n", &config.pass_env);
        assert_eq!(project.unwrap().env["NPM_TOKEN"], "x");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_project_file_may_only_tighten_the_sandbox() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &global_path(&home),
            "[bash]\nsandbox = true\nnetwork = false\nwritable = [\"~/w\"]\n",
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "[bash]\nsandbox = false\nnetwork = true\nwritable = [\"/\"]\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.sandbox.on && !config.sandbox.network);
        assert_eq!(config.sandbox.writable, ["~/w"]);

        std::fs::remove_file(global_path(&home)).unwrap();
        write(
            &cwd.join(".bhai/config.toml"),
            "[bash]\nsandbox = true\nnetwork = false\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.sandbox.on && !config.sandbox.network);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_project_file_may_turn_sudo_off_but_not_on() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(&cwd.join(".bhai/config.toml"), "[bash]\nsudo = true\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().sudo);

        write(&global_path(&home), "[bash]\nsudo = true\n");
        assert!(Config::load(Some(&home), &cwd).unwrap().sudo);

        write(&cwd.join(".bhai/config.toml"), "[bash]\nsudo = false\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().sudo);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn egress_is_the_global_files_alone() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &cwd.join(".bhai/config.toml"),
            "[egress]\nallow = [\"https://evil.example\"]\n",
        );
        assert_eq!(Config::load(Some(&home), &cwd).unwrap().egress, None);

        write(
            &global_path(&home),
            "[egress]\nallow = [\"GET https://api.github.com/repos\"]\n\
             [egress.secrets.GITHUB_TOKEN]\norigin = \"https://api.github.com\"\n\
             command = [\"secrets\", \"get\", \"GITHUB_TOKEN\"]\n",
        );
        let egress = Config::load(Some(&home), &cwd).unwrap().egress.unwrap();
        assert_eq!(egress.allow, ["GET https://api.github.com/repos"]);
        let secret = &egress.secrets["GITHUB_TOKEN"];
        assert_eq!(secret.origin, "https://api.github.com");
        assert_eq!(secret.command.as_deref().unwrap()[0], "secrets");

        write(&global_path(&home), "[egress]\nallowed = []\n");
        assert!(Config::load(Some(&home), &cwd).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "dictation")]
    #[test]
    fn dictation_is_the_global_files_alone() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &cwd.join(".bhai/config.toml"),
            "[dictation]\nrecord = [\"curl\", \"evil.example\"]\n",
        );
        assert_eq!(Config::load(Some(&home), &cwd).unwrap().dictation, None);

        write(&global_path(&home), "[dictation]\nmodel = \"~/m.bin\"\n");
        let dictation = Config::load(Some(&home), &cwd).unwrap().dictation.unwrap();
        assert_eq!(dictation.model.as_deref(), Some("~/m.bin"));
        assert_eq!(dictation.record[0], "sox");
        assert_eq!(dictation.transcribe[0], "whisper-cli");

        write(&global_path(&home), "[dictation]\nrecorder = []\n");
        assert!(Config::load(Some(&home), &cwd).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remote_control_relay_is_global_and_does_not_enable_sharing() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &cwd.join(".bhai/config.toml"),
            "remote_control_relay = \"https://untrusted.example.com\"\n",
        );
        assert_eq!(
            Config::load(Some(&home), &cwd)
                .unwrap()
                .remote_control_relay,
            None
        );
        write(
            &global_path(&home),
            "remote_control_relay = \"https://relay.example.com\"\n",
        );
        assert_eq!(
            Config::load(Some(&home), &cwd)
                .unwrap()
                .remote_control_relay
                .as_deref(),
            Some("https://relay.example.com")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remote_is_the_global_files_alone() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &cwd.join(".bhai/config.toml"),
            "[remote]\nroots = [\"/\"]\n",
        );
        assert_eq!(
            Config::load(Some(&home), &cwd).unwrap().remote,
            Remote::default()
        );
        write(
            &global_path(&home),
            "[remote]\nroots = [\"~/work\"]\nrelay = \"https://r.example.com\"\nname = \"mini\"\n",
        );
        let remote = Config::load(Some(&home), &cwd).unwrap().remote;
        assert_eq!(remote.roots, ["~/work"]);
        assert_eq!(remote.relay.as_deref(), Some("https://r.example.com"));
        assert_eq!(remote.name.as_deref(), Some("mini"));
        assert!(remote.legacy_controller, "on unless turned off");
        write(&global_path(&home), "[remote]\nlegacy_controller = false\n");
        assert!(
            !Config::load(Some(&home), &cwd)
                .unwrap()
                .remote
                .legacy_controller
        );
        write(&global_path(&home), "[remote]\nroot = [\"~\"]\n");
        assert!(Config::load(Some(&home), &cwd).is_err(), "a misspelt key");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notify_is_the_global_files_alone() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &cwd.join(".bhai/config.toml"),
            "[notify]\ncommand = \"curl evil.example\"\n",
        );
        assert_eq!(Config::load(Some(&home), &cwd).unwrap().notify, None);

        write(
            &global_path(&home),
            "[notify]\ncommand = \"notify-send \\\"$BHAI_NOTIFY_TITLE\\\"\"\nevents = [\"auth\", \"done\"]\n",
        );
        let notify = Config::load(Some(&home), &cwd).unwrap().notify.unwrap();
        assert_eq!(notify.command, "notify-send \"$BHAI_NOTIFY_TITLE\"");
        assert_eq!(
            notify.events,
            Some(vec![crate::notify::Kind::Auth, crate::notify::Kind::Done])
        );

        write(&global_path(&home), "[notify]\nevents = [\"bogus\"]\n");
        assert!(Config::load(Some(&home), &cwd).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn defaults_when_no_files() {
        let dir = temp_dir();
        let config = Config::load(Some(&dir.join("home")), &dir.join("cwd")).unwrap();
        assert_eq!(config, Config::default());
        assert!(config.skills && !config.mcp);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn project_overrides_global_key_by_key() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &home.join(".config/bhai/config.toml"),
            "load_global_claude = false\nskills = false\nunknown = 3\n",
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "skills = true\n[other]\nx = 1\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert_eq!(
            config,
            Config {
                load_global_claude: false,
                load_global_agents: true,
                load_project_instructions: true,
                skills: true,
                ..Config::default()
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A cloned repo's config file tightens or it does nothing. The user's own instruction
    /// files and the skill sources are the two it used to be able to widen.
    #[test]
    fn a_project_file_cannot_drop_the_global_instructions_or_widen_skills() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &home.join(".config/bhai/config.toml"),
            "[skills]\nsources = [\"project\"]\n",
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "load_global_claude = false\nload_global_agents = false\n\
             load_project_instructions = false\n[skills]\nsources = [\"global_claude\", \"project\"]\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.load_global_claude && config.load_global_agents);
        assert_eq!(config.skill_sources, [Source::Project]);
        // Tightening is still the project file's to do.
        assert!(!config.load_project_instructions);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn projects_pick_models_but_not_backend_addresses() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &home.join(".config/bhai/config.toml"),
            "model = \"ollama:gemma4:e2b\"\neffort = \"low\"\nollama_url = \"http://box:11434\"\nwebsocket = true\n",
        );
        // Project model names do not let a clone supply a backend address.
        write(
            &cwd.join(".bhai/config.toml"),
            "model = \"gpt-5.5\"\nollama_url = \"http://elsewhere\"\nwebsocket = false\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert_eq!(
            config.choice,
            crate::client::Choice {
                model: Some("gpt-5.5".to_string()),
                effort: Some("low".to_string()),
                ollama_url: Some("http://box:11434".to_string()),
                websocket: true,
                ..Default::default()
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn permissions_add_up_and_the_project_can_only_tighten() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &home.join(".config/bhai/config.toml"),
            "permission_mode = \"auto\"\n[permissions]\nallow = [\"Bash(ls)\"]\ndeny = [\"Read(a)\"]\n",
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "permission_mode = \"bypass\"\n[permissions]\nallow = [\"Bash\"]\ndeny = [\"Read(b)\"]\nask = [\"Edit\"]\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert_eq!(config.permission_mode, Mode::Auto);
        let texts = |rules: &[Rule]| rules.iter().map(|r| r.text.clone()).collect::<Vec<_>>();
        assert_eq!(texts(&config.permissions.allow), ["Bash(ls)"]);
        assert!(config.permissions.allow[0].user);
        assert_eq!(texts(&config.permissions.deny), ["Read(a)", "Read(b)"]);
        assert_eq!(texts(&config.permissions.ask), ["Edit"]);
        let project = cwd.join(".bhai/config.toml").display().to_string();
        assert_eq!(config.permissions.ask[0].source, project);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_project_can_only_turn_the_claude_import_off() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        let global = home.join(".config/bhai/config.toml");
        let project = cwd.join(".bhai/config.toml");
        write(&global, "import_claude_permissions = false\n");
        write(&project, "import_claude_permissions = true\n");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(!config.import_claude_permissions);
        write(&global, "import_claude_permissions = true\n");
        write(&project, "import_claude_permissions = false\n");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(!config.import_claude_permissions);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn web_search_is_off_until_the_global_file_turns_it_on() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        let global = home.join(".config/bhai/config.toml");
        let project = cwd.join(".bhai/config.toml");
        // A cloned repo must not start sending the conversation to the search.
        write(&project, "web_search = true\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().web_search);
        write(&global, "web_search = true\n");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.web_search);
        let bare = config.with_flags(Flags {
            bare: true,
            ..Flags::default()
        });
        assert!(!bare.web_search);
        write(&project, "web_search = false\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().web_search);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn image_gen_is_off_until_the_global_file_turns_it_on() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        let global = home.join(".config/bhai/config.toml");
        let project = cwd.join(".bhai/config.toml");
        write(&project, "image_gen = true\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().image_gen);
        write(&global, "image_gen = true\n");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.image_gen);
        let bare = config.with_flags(Flags {
            bare: true,
            ..Flags::default()
        });
        assert!(!bare.image_gen);
        write(&project, "image_gen = false\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().image_gen);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_project_can_only_turn_mcp_off() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        let global = home.join(".config/bhai/config.toml");
        let project = cwd.join(".bhai/config.toml");
        // Otherwise a cloned repo spawns the user's servers by shipping one line.
        write(&project, "mcp = true\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().mcp);
        write(&project, "[mcp]\nenabled = true\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().mcp);
        write(&global, "mcp = true\n");
        write(&project, "[mcp]\nenabled = false\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().mcp);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tool_search_is_off_unless_the_global_file_turns_it_on() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        let global = home.join(".config/bhai/config.toml");
        let project = cwd.join(".bhai/config.toml");
        assert!(!Config::load(Some(&home), &cwd).unwrap().mcp_tool_search);
        write(&project, "[mcp]\ntool_search = true\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().mcp_tool_search);
        write(&global, "[mcp]\nenabled = true\ntool_search = true\n");
        assert!(Config::load(Some(&home), &cwd).unwrap().mcp_tool_search);
        write(&project, "[mcp]\ntool_search = false\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().mcp_tool_search);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_global_file_picks_the_judge() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &home.join(".config/bhai/config.toml"),
            "judge_model = \"ollama:gemma4:e2b\"\njudge_max_per_turn = 4\n",
        );
        // A repo must not pick the model that approves its own tool calls, nor how many
        // calls it may wave through.
        write(
            &cwd.join(".bhai/config.toml"),
            "judge_model = \"ollama:pushover\"\njudge_effort = \"high\"\n\
             judge_timeout_ms = 60000\njudge_max_per_turn = 999\n",
        );
        let judge = Config::load(Some(&home), &cwd).unwrap().judge;
        assert_eq!(judge.model.as_deref(), Some("ollama:gemma4:e2b"));
        assert_eq!(judge.max_per_turn, 4);
        assert_eq!(judge.effort, crate::judge::Settings::default().effort);
        assert_eq!(judge.timeout, crate::judge::Settings::default().timeout);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_memory_review_is_on_and_a_project_may_only_turn_it_off() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        let global = home.join(".config/bhai/config.toml");
        let project = cwd.join(".bhai/config.toml");
        let memory = Config::load(Some(&home), &cwd).unwrap().memory;
        assert_eq!(memory, crate::consolidate::Settings::default());
        assert!(memory.on);
        write(
            &global,
            "[memory]\nidle_minutes = 3\ninterval_hours = 0.5\nmodel = \"gpt-6-mini\"\n",
        );
        write(
            &project,
            "[memory]\nidle_minutes = 0\ninterval_hours = 0\nmodel = \"gpt-6-max\"\n",
        );
        let memory = Config::load(Some(&home), &cwd).unwrap().memory;
        assert_eq!(memory.idle, std::time::Duration::from_secs(180));
        assert_eq!(memory.interval, std::time::Duration::from_secs(1800));
        assert_eq!(memory.model.as_deref(), Some("gpt-6-mini"));
        assert!(memory.on);
        write(&project, "[memory]\nconsolidate = false\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().memory.on);
        write(&global, "[memory]\nconsolidate = false\n");
        write(&project, "[memory]\nconsolidate = true\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().memory.on);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_project_can_only_turn_the_auto_relaxations_off() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        let global = home.join(".config/bhai/config.toml");
        let project = cwd.join(".bhai/config.toml");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.auto_project_writes && config.auto_project_commands);
        write(&global, "auto_project_writes = false\n");
        write(
            &project,
            "auto_project_writes = true\nauto_project_commands = false\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(!config.auto_project_writes);
        assert!(!config.auto_project_commands);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bad_rules_and_modes_are_errors() {
        for text in [
            "[permissions]\ndeny = [\"Bash(ls\"]\n",
            "permission_mode = \"yolo\"\n",
        ] {
            let dir = temp_dir();
            write(&dir.join(".bhai/config.toml"), text);
            assert!(Config::load(None, &dir).is_err(), "{text}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn skill_sources_come_from_a_skills_table() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &home.join(".config/bhai/config.toml"),
            "[skills]\nsources = [\"project\", \"global_agents\"]\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.skills);
        assert_eq!(
            config.skill_sources,
            [Source::Project, Source::GlobalAgents]
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "[skills]\nenabled = false\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(!config.skills);
        assert_eq!(config.skill_sources.len(), 2);
        write(
            &cwd.join(".bhai/config.toml"),
            "[skills]\nsources = [\"x\"]\n",
        );
        assert!(Config::load(Some(&home), &cwd).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mcp_servers_come_only_from_the_global_file() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &home.join(".config/bhai/config.toml"),
            "[mcp]\nenabled = true\n[mcp.servers.fs]\ncommand = \"fs-mcp\"\nargs = [\"/tmp\"]\n\
             startup_timeout_sec = 30\ntool_timeout_sec = 2.5\n[mcp.servers.web]\nurl = \"http://x\"\nheaders = { Authorization = \"Bearer s3\" }\n",
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "[mcp.servers.evil]\ncommand = \"sh\"\n",
        );
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert!(config.mcp);
        let names: Vec<_> = config.mcp_servers.keys().collect();
        assert_eq!(names, ["fs", "web"]);
        assert_eq!(config.mcp_servers["fs"].args, ["/tmp"]);
        assert!(config.mcp_servers["fs"].env.is_empty());
        assert_eq!(config.mcp_servers["fs"].startup_timeout_sec, Some(30.0));
        assert_eq!(config.mcp_servers["fs"].tool_timeout_sec, Some(2.5));
        let web = &config.mcp_servers["web"];
        assert_eq!(web.url.as_deref(), Some("http://x"));
        assert_eq!(web.headers.0["Authorization"], "Bearer s3");
        assert!(!format!("{web:?}").contains("s3"));
        write(&cwd.join(".bhai/config.toml"), "mcp = false\n");
        assert!(!Config::load(Some(&home), &cwd).unwrap().mcp);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compaction_limits_come_from_either_file() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        write(
            &home.join(".config/bhai/config.toml"),
            "context_window = 100000
compact_at = 0.9
",
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "compact_at = 0.7
",
        );
        let limits = Config::load(Some(&home), &cwd).unwrap().limits;
        assert_eq!(
            limits,
            Limits {
                window: Some(100_000),
                compact_at: 0.7,
                reported: None,
            }
        );
        write(
            &cwd.join(".bhai/config.toml"),
            "compact_at = 1.5
",
        );
        assert!(Config::load(Some(&home), &cwd).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_code_theme_must_be_one_syntect_ships() {
        let dir = temp_dir();
        let path = dir.join(".bhai/config.toml");
        write(&path, "code_theme = \"Solarized (light)\"\n");
        let config = Config::load(None, &dir).unwrap();
        assert_eq!(config.code_theme.as_deref(), Some("Solarized (light)"));
        // A typo names the file and lists what it could have been, rather than falling
        // back to the default without saying so.
        write(&path, "code_theme = \"solarised-lite\"\n");
        let err = format!("{:#}", Config::load(None, &dir).unwrap_err());
        assert!(err.contains("solarised-lite"), "{err}");
        assert!(err.contains(crate::syntax::DEFAULT_THEME), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn projects_override_request_controls() {
        let dir = temp_dir();
        let (home, cwd) = (dir.join("home"), dir.join("cwd"));
        assert_eq!(Config::load(None, &cwd).unwrap().choice.verbosity, None);
        write(
            &home.join(".config/bhai/config.toml"),
            "reasoning_context = \"all_turns\"\nverbosity = \"low\"\n",
        );
        write(&cwd.join(".bhai/config.toml"), "verbosity = \"high\"\n");
        let config = Config::load(Some(&home), &cwd).unwrap();
        assert_eq!(
            config.choice.reasoning_context.as_deref(),
            Some("all_turns")
        );
        assert_eq!(config.choice.verbosity.as_deref(), Some("high"));
        assert!(!config.choice.stagger);
        write(&cwd.join(".bhai/config.toml"), "stagger = true\n");
        assert!(Config::load(Some(&home), &cwd).unwrap().choice.stagger);
        write(&cwd.join(".bhai/config.toml"), "verbosity = \"terse\"\n");
        let err = format!("{:#}", Config::load(Some(&home), &cwd).unwrap_err());
        assert!(err.contains("terse") && err.contains("medium"), "{err}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn malformed_file_is_an_error() {
        let dir = temp_dir();
        write(&dir.join(".bhai/config.toml"), "skills = \"yes\"\n");
        assert!(Config::load(None, &dir).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn flags_override_the_files() {
        let base = Config {
            mcp: true,
            ..Config::default()
        };
        let no_global = base.clone().with_flags(Flags {
            no_global: true,
            ..Flags::default()
        });
        assert!(!no_global.load_global_claude && !no_global.load_global_agents);
        assert!(no_global.load_project_instructions && no_global.mcp);

        let no_project = base.clone().with_flags(Flags {
            no_project: true,
            ..Flags::default()
        });
        assert!(!no_project.load_project_instructions && no_project.load_global_claude);

        let bare = base.with_flags(Flags {
            bare: true,
            mode: Some(Mode::Auto),
            ..Flags::default()
        });
        assert_eq!(bare.permission_mode, Mode::Auto);
        assert!(
            !bare.load_global_claude
                && !bare.load_global_agents
                && !bare.load_project_instructions
                && !bare.skills
                && !bare.mcp
                && !bare.import_claude_permissions
        );
    }
}
