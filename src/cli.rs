//! bhai: a very small coding agent. A few tools, one loop, one approval prompt.
//! Inference runs through the Codex CLI's ChatGPT-subscription credentials.

use crate::{
    agent, app, askpass, cache, childenv, client, config, daemon, egress, external, identity,
    input, instructions, judge, limits, mcp, memory, models, notify, ollama, permissions, profile,
    remote, sandbox, schedules, search, server, session, sessions, shutdown, skills, startup,
    statusline, syntax, title, tokens, tools, trace, tunnel, ui, workflow, worktrees,
};

#[path = "cli_args.rs"]
mod arguments;
#[path = "startup_editor.rs"]
mod startup_editor;
use startup_editor::StartupEditor;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event as TermEvent, KeyEvent, KeyboardEnhancementFlags,
    MouseEvent, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::crossterm::{execute, terminal};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};

use crate::agent::{AgentEvent, Control, Delegation, Saved};
use crate::app::App;
use crate::compact::Limits;
use crate::config::{Config, Flags};
use crate::judge::{Judge, ModelJudge};
use crate::permissions::Policy;
use crate::prompt::SystemPrompt;
use crate::session::Session;

/// How often the UI wakes up when nothing is happening (keeps the spinner moving).
const TICK: Duration = Duration::from_millis(120);

/// The shortest gap between two redraws. A fast stream hands the loop a delta at a time,
/// and each redraw costs the whole transcript, so bursts are coalesced into one frame
/// rather than drawn one by one.
const FRAME: Duration = Duration::from_millis(16);

enum Event {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    Session(session::Event),
    /// The forwarder fell behind and the channel dropped events, so what the stream sets
    /// is read from the session instead.
    Resync,
    /// Only a draw lets the terminal backend notice the new size and clear, and an idle
    /// tick does not draw.
    Resize,
    /// Whether the terminal is in front, for notifications.
    Focus(bool),
    /// sudo in a bash call wants a password.
    Askpass(askpass::Request),
    Tick,
    Skills(Vec<skills::Skill>),
}

/// Run the existing command-line frontend. May exit the process on CLI errors.
pub async fn entry() -> Result<()> {
    startup::begin();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let host = args.first().and_then(|arg| match arg.as_str() {
        crate::terminal_host::HOST_FLAG => Some(true),
        crate::terminal_host::DETACHED_FLAG => Some(false),
        _ => None,
    });
    if let Some(attached) = host {
        anyhow::ensure!(args.len() >= 2, "missing terminal host socket");
        let path = PathBuf::from(args.remove(1));
        args.remove(0);
        return crate::terminal_host::host(path, args, attached).await;
    }
    let native_child = args
        .first()
        .is_some_and(|arg| arg == crate::terminal_host::CHILD_FLAG);
    if native_child {
        args.remove(0);
    }
    let native_socket = native_child
        .then(|| std::env::var_os(crate::terminal_host::SOCKET_ENV))
        .flatten()
        .map(PathBuf::from);
    if let Some(socket) = &native_socket {
        crate::terminal_host::record_panics(socket.clone());
    }
    let result = Box::pin(command(args, native_child, native_socket.clone())).await;
    if let (Err(error), Some(socket)) = (&result, &native_socket) {
        crate::terminal_host::record_failure(socket, &format!("{error:#}"));
    }
    result
}

async fn command(
    args: Vec<String>,
    native_child: bool,
    native_socket: Option<PathBuf>,
) -> Result<()> {
    // sudo runs this as `SUDO_ASKPASS`, and reads its stdout as the password.
    if args.first().is_some_and(|a| a == askpass::FLAG) {
        std::process::exit(askpass::helper(&args[1..]));
    }
    let forwarded = args.clone();
    let cli = arguments::Cli::parse(std::iter::once("bhai".to_string()).chain(args))
        .unwrap_or_else(|error| error.exit());
    // Validate run options before any command has effects.
    let mut args = cli.into_args().unwrap_or_else(|error| error.exit());
    if args.tart {
        return crate::tart::launch(forwarded).await;
    }
    if let Some(options) = args.relay {
        return crate::relay::serve(options).await;
    }
    if let Some(address) = &args.rc {
        args.rc = Some(crate::relay::address(address)?);
        if args.headless && args.serve.is_none() {
            args.serve = Some(0);
        }
    }
    if !native_child && native_session(&args) {
        use std::io::IsTerminal as _;
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            if crate::terminal_host::launch(forwarded).await?
                == crate::terminal_host::Ended::Detached
            {
                println!(
                    "bhai: the session is still running; bhai ls lists it and bhai attach <session_id> returns to it"
                );
            }
            return Ok(());
        }
    }
    if !matches!(&args.command, Some(arguments::Command::Attach { .. })) {
        tools::bash::kill_all_on_signal()?;
    }
    if let Some(dir) = &args.cd {
        std::env::set_current_dir(dir)
            .with_context(|| format!("could not use project directory {}", dir.display()))?;
    }
    if let Some(prompt) = args.exec.take() {
        args.exec = Some(exec_prompt(prompt, std::io::stdin())?);
    }
    match args.command.take() {
        Some(arguments::Command::Models) => {
            let roots = instructions::Roots::from_env(std::env::current_dir()?);
            let config = Config::load(roots.home.as_deref(), &roots.cwd)?.with_flags(args.flags);
            let client = client::Client::new(&config.choice)?;
            let found = models::discover(client.ollama_url()).await;
            println!("{}", models_output(&found, args.json)?);
            if found.models.is_empty() {
                bail!("no models discovered; see discovery notes");
            }
            return Ok(());
        }
        Some(arguments::Command::Identities) => return identities(),
        Some(arguments::Command::Completions { shell }) => {
            let mut grammar = arguments::Cli::completions();
            clap_complete::generate(shell, &mut grammar, "bhai", &mut std::io::stdout());
            return Ok(());
        }
        Some(arguments::Command::Sessions { command }) => {
            let dir = std::env::current_dir()?.join(sessions::DIR);
            match command {
                Some(arguments::SessionsCommand::Prune { keep }) => print!(
                    "{}",
                    sessions::prune_report(&sessions::prune(
                        &dir,
                        keep.unwrap_or(sessions::PRUNE_KEEP)
                    ))
                ),
                Some(arguments::SessionsCommand::Minimised) => {
                    let active = crate::peers::directory()
                        .context("HOME is needed to find active sessions")?;
                    print!(
                        "{}",
                        crate::peers::minimised_report(&crate::peers::list(&active).await?)
                    );
                }
                None => {
                    if let Some(active) = crate::peers::directory() {
                        print!(
                            "{}",
                            crate::peers::report(&crate::peers::list(&active).await?)
                        );
                    }
                    println!("\nSaved sessions (this project):");
                    print!("{}", sessions::report(&sessions::list(&dir)));
                }
            }
            return Ok(());
        }
        Some(arguments::Command::Attach {
            target,
            token,
            session,
            ssh,
            ssh_args,
            remote_token_file,
        }) => {
            let ssh = ssh.map(|dest| (tunnel::Ssh::new(dest, ssh_args), remote_token_file));
            return attach(
                target.as_deref(),
                token,
                args.token_file.as_deref(),
                session.as_deref(),
                ssh,
            )
            .await;
        }
        Some(arguments::Command::Serve { port, open }) => return serve(port, open, args).await,
        Some(arguments::Command::Daemon { command }) => {
            return match command {
                arguments::DaemonCommand::Run { port, relay } => {
                    crate::machine::run(port, relay).await
                }
                arguments::DaemonCommand::Install => crate::machine::install(),
                arguments::DaemonCommand::Uninstall => crate::machine::uninstall(),
                arguments::DaemonCommand::Status => crate::machine::status(),
            };
        }
        Some(arguments::Command::Pair) => return crate::pair::pair().await,
        Some(arguments::Command::Devices { command }) => {
            return match command {
                None => crate::pair::list(),
                Some(arguments::DevicesCommand::Revoke { device }) => crate::pair::revoke(&device),
            };
        }
        Some(arguments::Command::Usage) => {
            let body = limits::fetch_now().await?;
            println!("{}", limits::report(&body, chrono::Local::now()));
            return Ok(());
        }
        Some(arguments::Command::Mcp { command }) => {
            let cwd = std::env::current_dir()?;
            let roots = instructions::Roots::from_env(cwd);
            let config = Config::load(roots.home.as_deref(), &roots.cwd)?;
            let name = match command {
                arguments::McpCommand::Login { server } => {
                    return mcp_login(&roots, &config, true, &server).await;
                }
                arguments::McpCommand::Logout { server } => {
                    return mcp_login(&roots, &config, false, &server).await;
                }
                arguments::McpCommand::Approve { server } => server,
            };
            let server = mcp::servers::approve(&roots, &config.mcp_servers, &name)?;
            let what = match &server.url {
                Some(url) => url.clone(),
                None => format!("{} {}", server.command, server.args.join(" "))
                    .trim()
                    .to_string(),
            };
            println!("approved {name} as `{what}` from {}", server.source);
            println!("it starts with the next bhai in this project");
            return Ok(());
        }
        Some(arguments::Command::Exec { .. }) | None => {}
    }

    // `bhai --probe [prompt]` does one non-interactive model call, for checking that
    // auth and the wire format still work without entering the TUI.
    if let Some(prompt) = args.probe.take() {
        let setup = load(Flags::default(), identity::DEFAULT, None).await?;
        let hub = setup.prompt.mcp.clone();
        let result = probe(setup, prompt).await;
        shutdown(hub).await;
        return result;
    }
    // `bhai --cache-check [minutes]` sends a few calls on one prefix and checks the cache
    // served it; with minutes, one more call after that long checks it lasted.
    if let Some(wait) = args.cache_check.take() {
        let setup = load(Flags::default(), identity::DEFAULT, None).await?;
        let hub = setup.prompt.mcp.clone();
        let result = cache_check(setup, wait).await;
        shutdown(hub).await;
        if !result? {
            std::process::exit(1);
        }
        return Ok(());
    }
    // `bhai --judge-eval [file]` scores the judge against a file of cases.
    if let Some(file) = args.judge_eval.take() {
        let setup = load(Flags::default(), identity::DEFAULT, None).await?;
        let hub = setup.prompt.mcp.clone();
        let result = judge_eval(setup, file).await;
        shutdown(hub).await;
        if !result? {
            std::process::exit(1);
        }
        return Ok(());
    }
    let args = with_env_mode(args).unwrap_or_else(|error| {
        use clap::CommandFactory;
        arguments::Cli::command()
            .error(clap::error::ErrorKind::InvalidValue, error.to_string())
            .exit()
    });
    let editable_startup = native_socket.is_some() && native_session(&args);
    let mut startup_editor = if editable_startup && !args.pick {
        Some(StartupEditor::start(input::Editor::default())?)
    } else {
        None
    };
    let cwd = std::env::current_dir()?;
    let dir = cwd.join(sessions::DIR);
    let resume = match args.pick {
        true => match pick(&dir)? {
            Some(id) => Some(Some(id)),
            None => return Ok(()),
        },
        false => args.resume.clone(),
    };
    if editable_startup && args.pick {
        startup_editor = Some(StartupEditor::start(input::Editor::default())?);
    }
    let resumed = match &resume {
        Some(id) => Some(sessions::find(&dir, id.as_deref())?),
        None => None,
    };
    let session_id = resumed.as_ref().map_or_else(
        || uuid::Uuid::new_v4().to_string(),
        |loaded| loaded.header.session.clone(),
    );
    let diagnostics = sessions::debug_dir(&cwd, &session_id);
    sessions::private_dir(&sessions::scratch_dir(&cwd, &session_id))?;
    let _trace = trace::init(
        args.profile
            .then(|| diagnostics.join("trace.jsonl"))
            .as_deref(),
    )?;
    startup::mark("resume");
    let mut warnings = Vec::new();
    let name = match &resumed {
        Some(loaded) => resumed_identity(&loaded.header, &cwd, &mut warnings),
        None => args
            .identity
            .clone()
            .unwrap_or_else(|| identity::DEFAULT.to_string()),
    };
    let interactive = !args.headless && args.workflow.is_none() && args.exec.is_none();
    use std::io::IsTerminal as _;
    let can_pick = interactive && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let backdrop_ready = if interactive {
        if let Some(light) = crate::backdrop::light(!native_child) {
            syntax::set_light(light);
            None
        } else {
            native_socket.clone().map(|socket| {
                let changed = Arc::new(tokio::sync::Notify::new());
                let ready = Arc::clone(&changed);
                tokio::spawn(async move {
                    if let Some(light) = crate::terminal_host::initial_backdrop(&socket).await {
                        syntax::set_light(light);
                        ready.notify_one();
                    }
                });
                changed
            })
        }
    } else {
        None
    };
    let Setup {
        session: _,
        prompt,
        policy,
        delegation,
        limits,
        judge,
        title: titled,
        private,
        choice,
        statusline,
        sudo,
        remote_control_relay,
        memory,
    } = load(args.flags, &name, Some(&session_id)).await?;
    let private = private && resume.is_none();
    if private {
        crate::privacy::raw_logging_disabled(std::env::var_os("BHAI_DEBUG_SSE").as_deref())?;
    }
    // `--workflow` and `exec` answer every approval but the workflow's own with no, so a
    // call the rules leave at `Ask` is refused for good. The agent is told that rather
    // than told to ask someone who is not there. `exec --serve` has the server to ask.
    let unattended = args.workflow.is_some()
        || (args.exec.is_some() && args.serve.is_none() && args.rc.is_none());
    let policy = match unattended {
        true => policy.unattended(),
        false => policy,
    };
    let hub = prompt.mcp.clone();
    let identity = prompt.identity.clone();
    let mut client = client::Client::new(&choice)?.with_session(&session_id);
    if resumed.is_none()
        && args.model.is_none()
        && identity.model.is_none()
        && !client::has_configured_model(&choice)
    {
        let effort = args
            .effort
            .as_deref()
            .or(identity.effort.as_deref())
            .unwrap_or(client.effort());
        match startup_model(client.ollama_url(), effort, can_pick, &mut startup_editor).await {
            Ok(Some((model, effort))) => client = client.with_overrides(Some(model), effort),
            other => {
                shutdown(hub).await;
                return other.map(|_| ());
            }
        }
    }
    let defaults = (client.model().to_string(), client.effort().to_string());
    let mut client = client.with_overrides(identity.model.clone(), identity.effort.clone());
    // A resumed session goes back on the model it was last on: that is what its cached
    // prefix and its encrypted reasoning belong to. `--model` still wins over both.
    if let Some(loaded) = &resumed {
        client = client
            .with_overrides(Some(loaded.model.clone()), Some(loaded.effort.clone()))
            .with_session(&loaded.header.session)
            .with_cache_key(loaded.header.cache_key.as_deref());
    }
    // On a model that takes effort updates, the history's last one is the effort in
    // force, and `--effort` becomes the next one rather than a new request effort.
    let updates = client::takes_effort_updates(client.model())
        && args
            .model
            .as_ref()
            .is_none_or(|model| model == client.model());
    let client = match (&resumed, updates) {
        (Some(loaded), true) => {
            let announced = client::announced_effort(&loaded.items).map(str::to_string);
            client.with_effort_in_force(args.effort.clone().or(announced))
        }
        (None, true) => client.with_overrides(None, args.effort.clone()),
        (_, false) => client.with_overrides(args.model.clone(), args.effort.clone()),
    };
    let client = client
        .strict_cache(args.strict_cache)
        .with_window(limits.window)
        .log_headers(args.profile.then(|| diagnostics.join("headers.jsonl")));
    startup::mark("client");
    // Fail before taking over the terminal if the backend cannot serve the model.
    if let Err(e) = client.preflight().await {
        shutdown(hub).await;
        if can_pick && client.provider() == client::Provider::Codex {
            drop(startup_editor.take());
            models::pick_startup(
                models::Catalogue {
                    models: Vec::new(),
                    notes: vec![
                        "Run `codex login` in your terminal, then retry bhai.".into(),
                        format!("{e:#}"),
                    ],
                },
                client.effort(),
            )?;
            return Ok(());
        }
        return Err(e);
    }
    startup::mark("preflight");
    // Otherwise the backend's list is read for a window only on a `/model` switch.
    let limits = Limits {
        reported: models::cached_window(client.model()),
        ..limits
    };
    let saved = match resumed {
        Some(loaded) => {
            // Only `--model` can put a resumed session on another model now, so this is
            // the user being told what they asked for.
            if (loaded.model.as_str(), loaded.effort.as_str()) != (client.model(), client.effort())
            {
                warnings.push(format!(
                    "warning: the session ran on {} ({}), now {} ({}), so the cached prefix will differ",
                    loaded.model,
                    loaded.effort,
                    client.model(),
                    client.effort()
                ));
            }
            warnings.push(format!(
                "resumed session {} ({} items) on {} ({})",
                loaded.header.session,
                loaded.items.len(),
                client.model(),
                client.effort_in_force()
            ));
            warnings.extend(loaded.warnings.iter().map(|w| format!("warning: {w}")));
            let mut writer = sessions::Writer::resume(&dir, &loaded)?;
            let mut history = loaded.items;
            let children = dir.join(&loaded.header.session);
            for report in agent::saved_child_reports(&children, &loaded.child_reports) {
                writer.append(&report)?;
                history.push(report);
            }
            for report in agent::abandoned_with_reports(&history, Some(&children)) {
                writer.append(&report)?;
                history.push(report);
            }
            Saved { writer, history }
        }
        None => {
            let header = sessions::Header::new(
                client.session_id(),
                &identity.name,
                client.model(),
                client.effort(),
                &cwd,
            );
            Saved {
                writer: sessions::Writer::create(&dir, header),
                history: Vec::new(),
            }
        }
    };
    let mut notices = prompt.notices();
    notices.extend(warnings);
    // Before this session has started a child, so what is swept is the ended sessions'.
    let worktrees = worktrees::Place::new(&cwd);
    notices.extend(worktrees.startup());
    worktrees::settle_at_exit(worktrees);
    if let Some(Err(e)) = statusline.as_deref().map(statusline::Template::parse) {
        notices.push(format!(
            "statusline in the global config does not parse, so the built-in bar is shown: {e}"
        ));
    }
    if args.trust {
        notices.push(policy.trust()?);
    }
    // The trust question, put to the user in the tui when the store does not know this
    // project. Until it is answered the session is in `ask`, whatever the config asked
    // for, since `auto` and `bypass` run code the project supplies.
    let held_back = policy.mode() != policy.wanted();
    let trust_gate = (held_back && interactive).then(|| app::TrustGate {
        root: cwd.display().to_string(),
        rules: policy.repo_rules(),
        mode: policy.wanted(),
    });
    if trust_gate.is_none() || policy.trust_changed() {
        notices.extend(policy.trust_notice());
    }
    // Before the session starts, so the bash tool's description never changes under the
    // cached prefix.
    let askpass = match (sudo, interactive) {
        (true, true) => match askpass::start() {
            Ok(started) => Some(started),
            Err(e) => {
                notices.push(format!(
                    "[bash] sudo is off: could not listen for sudo: {e}"
                ));
                None
            }
        },
        (true, false) => {
            notices.push("[bash] sudo asks in the terminal, so it is off without one".to_string());
            None
        }
        (false, _) => None,
    };
    let (guard, requests) = askpass.unzip();
    // Nothing will ask, so say why the mode is not the one that was asked for.
    if held_back && !interactive {
        notices.push(format!(
            "{} mode needs this project trusted; running in {}. Start with --trust to \
allow it.",
            policy.wanted(),
            policy.mode()
        ));
    }
    // A project file replacing `general` is silent otherwise, and what it says is the
    // system prompt of every turn.
    if identity.name != identity::DEFAULT || identity.source.starts_with("./") {
        notices.insert(
            0,
            format!("identity: {} ({})", identity.name, identity.source),
        );
    }
    let skills = prompt.skills.clone();
    let skill_reload = prompt
        .reload
        .clone()
        .map(|reload| (reload, prompt.identity.clone()));
    let workflows = workflow::discover(&instructions::Roots::from_env(cwd.clone()));
    notices.extend(workflows.errors.iter().cloned());
    // A review runs while no one watches, so the next run that stays up says what it did.
    if !private && args.workflow.is_none() && args.exec.is_none() {
        notices.extend(crate::consolidate::last_review(&delegation.cache_root));
    }
    startup::mark("session");

    // Bind before taking over the terminal so a busy port or a bad token is a plain error.
    let listener = match args.serve {
        Some(port) => {
            let env = std::env::var(server::TOKEN_ENV).ok();
            let bound = match server::token(args.token_file.as_deref(), env) {
                Ok(token) => server::bind(port).await.map(|l| (l, token)),
                Err(e) => Err(e),
            };
            match bound {
                Ok(bound) => Some(bound),
                Err(e) => {
                    shutdown(hub).await;
                    return Err(e);
                }
            }
        }
        None => None,
    };
    let usage_log = args.profile.then(|| diagnostics.join("usage.jsonl"));
    let history = saved.history.clone();
    let session_id = saved.writer.header.session.clone();
    let ollama_url = client.ollama_url().to_string();
    // `/statusline <request>` is one small call, on the judge's model like the title's.
    let designer: Arc<dyn statusline::Design> = Arc::new(statusline::ModelDesigner::new(
        client.clone(),
        judge.model.clone(),
    ));
    // Only a run that stays up fires schedules, so only there may the model set one.
    let schedules = (!private && args.workflow.is_none() && args.exec.is_none())
        .then(|| session_schedules(&cwd, &session_id))
        .flatten()
        .map(Arc::new);
    let delegation = Delegation {
        schedules: schedules.clone(),
        ..delegation
    };
    let (session, events) = start(
        client,
        prompt,
        policy,
        judge,
        // A run that stays up is watched, in the terminal, `bhai attach` or `/sessions`;
        // `--workflow` and `exec` end with no one to show a title to.
        titled && args.workflow.is_none() && args.exec.is_none(),
        usage_log,
        delegation,
        saved,
        limits,
        // Like schedules, only for a run that stays up.
        (args.workflow.is_none() && args.exec.is_none()).then_some(memory),
    );
    // What the server answers `/skills` and `/models` with.
    session.set_skills(skills.clone());
    session.set_ollama_url(ollama_url.clone());
    if private {
        start_private(&session).await?;
    }
    // The daemon lists only sessions in the peer registry, which a private one is not.
    let mut remote_control =
        crate::relay::Controller::new(remote_control_relay).deferring(!private);
    let rc_pairing = if let Some(relay) = &args.rc {
        crate::machine::ensure(relay);
        remote_control
            .enable(relay, Arc::clone(&session), session_id.clone())
            .await?;
        let legacy = std::env::var_os("HOME")
            .is_some_and(|home| crate::relay::legacy_controller(std::path::Path::new(&home)));
        notices.push(match legacy {
            true => format!(
                "remote control: {relay}; machine key in ~/.bhai/control-key.pem; /rc reopens pairing"
            ),
            false => format!("remote control: {relay}; pair a phone with `bhai pair`"),
        });
        (interactive && legacy)
            .then(|| {
                crate::relay::Identity::machine()?
                    .qr(relay)
                    .map(|rows| (relay.clone(), rows))
            })
            .transpose()?
    } else {
        None
    };
    startup::end("start");
    // `--workflow` is a run of its own: no TUI, no turn, just the steps and their report.
    if let Some((name, input)) = args.workflow.clone() {
        for notice in &notices {
            eprintln!("bhai: {notice}");
        }
        let result = match workflow::find(&workflows.workflows, &name) {
            Ok(found) => headless_workflow(&session, found, input, args.workflow_yes).await,
            Err(e) => Err(e),
        };
        session.end(session::END_WITHIN).await;
        shutdown(hub).await;
        worktrees::settle();
        return result;
    }
    // `exec` is one prompt, run to the end of its turn with the events on stdout.
    if let Some(prompt) = args.exec.clone() {
        for notice in &notices {
            eprintln!("bhai: {notice}");
        }
        let served = match listener {
            Some((listener, token)) => {
                session.watch_background(crate::background::sources(hub.clone()));
                notify::watch(session.subscribe(), Arc::clone(&session.privacy));
                eprintln!(
                    "bhai: debug server on http://{} ({})",
                    listener.local_addr()?,
                    token.shown()
                );
                let session = Arc::clone(&session);
                Some(tokio::spawn(server::serve(listener, session, token.value)))
            }
            None => None,
        };
        let result = headless_exec(
            &session,
            prompt,
            args.json,
            served.is_some() || args.rc.is_some(),
        )
        .await;
        if let Some(server) = served {
            server.abort();
        }
        session.end(session::END_WITHIN).await;
        shutdown(hub).await;
        worktrees::settle();
        if !result? {
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(socket) = &native_socket {
        crate::terminal_host::record_lifecycle(
            socket.clone(),
            crate::sessions::debug_dir(&cwd, &session_id),
            &session,
        );
    }
    // Only a run that stays up receives messages from other local sessions.
    let _peer = if !private {
        if let Some(dir) = crate::peers::directory() {
            match crate::peers::register_terminal(
                &dir,
                &session_id,
                &cwd,
                &session,
                native_socket.clone(),
            )
            .await
            {
                Ok(peer) => Some(peer),
                Err(error) => {
                    eprintln!("bhai: session messaging unavailable: {error:#}");
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    // Only a run that stays up has a list to show it in.
    session.watch_background(crate::background::sources(hub.clone()));
    notify::watch(session.subscribe(), Arc::clone(&session.privacy));
    if args.headless {
        let (listener, token) = listener.expect("--headless is only accepted with --serve");
        session.entries().restore(&history);
        if let Some(schedules) = schedules {
            session.run_schedules(schedules);
        }
        // With no tui to hear of them, new skills go straight to the session.
        if let Some((reload, identity)) = skill_reload {
            let (tx, mut rx) = mpsc::unbounded_channel();
            tokio::spawn(watch_skills(reload, identity, skills, tx));
            let session = Arc::clone(&session);
            tokio::spawn(async move {
                while let Some(event) = rx.recv().await {
                    if let Event::Skills(skills) = event {
                        session.set_skills(skills);
                    }
                }
            });
        }
        for notice in &notices {
            eprintln!("bhai: {notice}");
        }
        // `bhai serve` reads this to know the session it started.
        eprintln!("bhai: session {session_id}");
        eprintln!(
            "bhai: debug server on http://{} ({})",
            listener.local_addr()?,
            token.shown()
        );
        let mut signals = shutdown::take_ending(true);
        let result = tokio::select! {
            result = server::serve(listener, Arc::clone(&session), token.value) => result,
            Some(signal) = signals.recv() => {
                stopped(&session, signal).await;
                Ok(())
            }
        };
        session.end(session::END_WITHIN).await;
        shutdown(hub).await;
        if let Some(hint) = sessions::exit_hint(&dir, &session_id) {
            say(&hint);
        }
        worktrees::settle();
        return result;
    }

    let prompts = input::History::load(
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/bhai/history.jsonl")),
    );
    let ready_terminal = match startup_editor {
        Some(editor) => editor.finish(),
        None => {
            take_terminal().map(|(terminal, modes)| (terminal, modes, input::Editor::default()))
        }
    };
    let (terminal, modes, draft) = match ready_terminal {
        Ok(terminal) => terminal,
        Err(error) => {
            session.end(session::END_WITHIN).await;
            shutdown(hub).await;
            return Err(error);
        }
    };
    // ratatui's own panic hook only leaves raw mode and the alternate screen. A crash is
    // exactly when the id is wanted, so the hint goes out after the panic message.
    let hook = std::panic::take_hook();
    let crashed = (dir.clone(), session_id.clone());
    std::panic::set_hook(Box::new(move |info| {
        // The sessions are in a static, so no unwinding or drop would end them.
        tools::bash::kill_all_panicking();
        tools::browser::kill_all();
        #[cfg(feature = "dictation")]
        crate::dictation::kill_all();
        modes.release();
        title::pop();
        hook(info);
        if let Some(hint) = sessions::exit_hint(&crashed.0, &crashed.1) {
            eprint!("{hint}");
        }
    }));
    // ctrl+c is a key here, so an interrupt comes from outside and still kills.
    let signals = shutdown::take_ending(false);
    let held = Arc::clone(&session);
    let result = run(
        terminal,
        modes,
        signals,
        session,
        events,
        listener,
        notices,
        skills,
        skill_reload,
        hub.clone(),
        &history,
        prompts,
        draft,
        workflows,
        trust_gate,
        ollama_url,
        session_id.clone(),
        limits,
        statusline,
        Some(designer),
        defaults,
        requests,
        schedules,
        None,
        rc_pairing,
        Some(remote_control),
        backdrop_ready,
        native_socket.is_some(),
    )
    .await;
    drop(guard);
    modes.release();
    title::pop();
    let restored = ratatui::try_restore();
    let signalled = result.as_ref().ok().copied().flatten();
    if let Some(signal) = signalled {
        stopped(&held, signal).await;
    }
    held.end(session::END_WITHIN).await;
    shutdown(hub).await;
    if let Some(hint) = sessions::exit_hint(&dir, &session_id) {
        say(&hint);
    }
    worktrees::settle();
    result?;
    if signalled.is_none() {
        restored.context("could not restore the terminal")?;
    }
    Ok(())
}

/// Take over the terminal for the tui, with every mode it can be put in. Without `ask`,
/// keyboard enhancement is assumed rather than asked for: a session on a terminal host
/// may have nothing attached to answer, which costs the query's 2s and loses
/// shift+enter, and each terminal that attaches later is a different one anyway. A
/// terminal without the protocol ignores the push.
fn take_terminal() -> Result<(ratatui::DefaultTerminal, Modes)> {
    let terminal = ratatui::try_init()
        .inspect_err(|_| {
            let _ = ratatui::try_restore();
        })
        .context("could not initialize the terminal")?;
    // The terminal keeps the title it had, for as far as it is willing to put it back.
    title::push();
    // Mouse capture is what turns the wheel into scroll events. It also takes over
    // click-drag, so terminals need shift (or option) held to select text while bhai runs.
    let mouse = execute!(std::io::stdout(), EnableMouseCapture).is_ok();
    let paste = execute!(std::io::stdout(), EnableBracketedPaste).is_ok();
    let focus = execute!(std::io::stdout(), EnableFocusChange).is_ok();
    // Disambiguated keys report shift+enter. Terminals that don't support the mode ignore it.
    let keyboard = execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok();
    let modes = Modes {
        mouse,
        paste,
        keyboard,
        focus,
    };
    Ok((terminal, modes))
}

/// `bhai serve`: the daemon, with a first session in the project root when `open`.
async fn serve(port: Option<u16>, open: bool, args: Args) -> Result<()> {
    let token = server::token(
        args.token_file.as_deref(),
        std::env::var(server::TOKEN_ENV).ok(),
    )?;
    let listener = server::bind(port.unwrap_or(server::DEFAULT_PORT)).await?;
    let common = [
        (args.profile, "--profile"),
        (args.strict_cache, "--strict-cache"),
        (args.flags.no_global, "--no-global"),
        (args.flags.no_project, "--no-project"),
        (args.flags.bare, "--bare"),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, flag)| flag.to_string())
    .collect();
    let daemon = daemon::Daemon::new(std::env::current_exe()?, std::env::current_dir()?, common);
    // A unit restarted after the daemon was killed picks up its `--open` session again
    // rather than opening another.
    let recovered = daemon.recover().await;
    if let Some(id) = recovered.filter(|_| open) {
        eprintln!("bhai: session {id}");
    } else if open {
        let first = daemon::Open {
            model: args.model,
            effort: args.effort,
            mode: args.flags.mode,
            resume: args
                .resume
                .map(|id| id.unwrap_or_else(|| "latest".to_string())),
            trust: args.trust,
            identity: args.identity,
            ..daemon::Open::default()
        };
        let id = daemon
            .open(first)
            .await
            .map_err(|(_, message)| anyhow::anyhow!(message))?;
        daemon.set_default(&id);
        eprintln!("bhai: session {id}");
    }
    // The same line `--serve` prints, so what reads one reads the other.
    eprintln!(
        "bhai: debug server on http://{} ({})",
        listener.local_addr()?,
        token.shown()
    );
    daemon::run(daemon, listener, token.value).await
}

fn local_session_id(target: &str) -> bool {
    !target.is_empty()
        && target
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        && !target.bytes().all(|c| c.is_ascii_digit())
}

/// Native IDs return to their original terminal; HTTP targets open a mirrored view.
/// With `ssh`, the port and token are reached through an owned tunnel.
async fn attach(
    target: Option<&str>,
    token: Option<String>,
    file: Option<&std::path::Path>,
    session: Option<&str>,
    ssh: Option<(tunnel::Ssh, Option<String>)>,
) -> Result<()> {
    let local = if ssh.is_none() && target.is_some_and(local_session_id) {
        anyhow::ensure!(
            token.is_none() && file.is_none() && session.is_none(),
            "a local session id takes no token or --session; use a port or URL for HTTP attachment"
        );
        let dir = crate::peers::directory().context("HOME is needed to find active sessions")?;
        let found = crate::peers::attachment(&dir, target.unwrap()).await?;
        if let Some(path) = &found.terminal {
            if crate::terminal_host::attach(path).await? == crate::terminal_host::Ended::Detached {
                println!(
                    "bhai: {} is still running; bhai attach {} returns to it",
                    found.id, found.id
                );
            }
            return Ok(());
        }
        Some(found)
    } else {
        None
    };
    tools::bash::kill_all_on_signal()?;
    let env = std::env::var(server::TOKEN_ENV).ok();
    let (base, token, through) = match ssh {
        None => match local {
            Some(found) => (found.base, found.token, None),
            None => (
                remote::base_url(target)?,
                remote::token(token, file, env)?,
                None,
            ),
        },
        Some((ssh, remote_file)) => {
            let port = match target.map(str::trim) {
                None | Some("") => server::DEFAULT_PORT,
                Some(port) => match port.parse() {
                    Ok(port) => port,
                    Err(_) => bail!(
                        "with --ssh the target is the server's port on that machine, not `{port}`"
                    ),
                },
            };
            let token = match (token, file, env) {
                (None, None, None) => {
                    let path = remote_file.as_deref().unwrap_or(tunnel::REMOTE_TOKEN);
                    ssh.token(path).await?
                }
                (token, file, env) => remote::token(token, file, env)?,
            };
            let name = format!("{}:{port}", ssh.dest);
            let tunnel = tunnel::Tunnel::open(ssh, tunnel::free_port()?, port);
            tunnel.first().await?;
            let base = format!("http://127.0.0.1:{}", *tunnel.local().borrow());
            (base, token, Some((tunnel, name)))
        }
    };
    let chosen = remote::choose(&base, &token, session).await?;
    let mut remote = remote::Remote::new(chosen.clone(), token);
    let base = match &through {
        // The tunnel's local end means nothing to the user; the host and port do.
        Some((tunnel, name)) => {
            let shown = format!("{name}{}", chosen.strip_prefix(&base).unwrap_or_default());
            remote = remote.through(shown.clone(), tunnel.state(), tunnel.local());
            shown
        }
        None => chosen,
    };
    let attached = remote::connect(remote).await?;
    let session = attached.session;
    let (model, effort) = session.model();
    let notices = vec![format!(
        "attached to {base}. What you type runs there; ctrl+c detaches and leaves the session running, esc interrupts its turn and enter on an empty prompt resumes it. \
!commands, @ files, pasted images and the commands that act on this machine are off."
    )];
    let (terminal, modes) = take_terminal()?;
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        modes.release();
        title::pop();
        hook(info);
    }));
    let prompts = input::History::load(
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/bhai/history.jsonl")),
    );
    let signals = shutdown::take_ending(false);
    let events = session.subscribe();
    // The served session's, which `run` puts in front of the view.
    let skills = session.skills();
    let result = run(
        terminal,
        modes,
        signals,
        session,
        events,
        None,
        notices,
        skills,
        None,
        None,
        &[],
        prompts,
        input::Editor::default(),
        workflow::Found::default(),
        None,
        ollama::DEFAULT_URL.to_string(),
        String::new(),
        Limits::default(),
        None,
        None,
        (model, effort),
        None,
        None,
        Some(attached.resync),
        None,
        None,
        None,
        false,
    )
    .await;
    if let Some((tunnel, _)) = through {
        tunnel.close().await;
    }
    modes.release();
    title::pop();
    let _ = ratatui::try_restore();
    say(&format!(
        "bhai: detached from {base}; the session keeps running there\n"
    ));
    result.map(|_| ())
}

/// Write to stderr, which a hangup may have closed, so a failed write is not a panic.
fn say(text: &str) {
    let _ = std::io::Write::write_all(&mut std::io::stderr(), text.as_bytes());
}

/// After `signal`: interrupt the turn so the history records it, and say what is lost.
async fn stopped(session: &Session, signal: i32) {
    crate::peers::withdraw(false);
    let queued = session.wind_down(shutdown::SETTLE).await;
    say(&format!(
        "bhai: {} stopped the session\n",
        shutdown::name(signal)
    ));
    for text in queued {
        say(&format!("bhai: queued and never sent: {text}\n"));
    }
}

/// Turn mouse capture on or off while running, for `/mouse`; returns the state it left.
fn set_capture(on: bool) -> bool {
    let done = match on {
        true => execute!(std::io::stdout(), EnableMouseCapture).is_ok(),
        false => execute!(std::io::stdout(), DisableMouseCapture).is_ok(),
    };
    // A command that did not run leaves capture as it was.
    done == on
}

/// The terminal modes the TUI turned on.
#[derive(Clone, Copy)]
struct Modes {
    mouse: bool,
    paste: bool,
    keyboard: bool,
    focus: bool,
}

impl Modes {
    /// Turn them off.
    fn release(self) {
        if self.focus {
            let _ = execute!(std::io::stdout(), DisableFocusChange);
        }
        if self.keyboard {
            let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
        }
        if self.paste {
            let _ = execute!(std::io::stdout(), DisableBracketedPaste);
        }
        if self.mouse {
            let _ = execute!(std::io::stdout(), DisableMouseCapture);
        }
    }

    /// Turn them back on after `release`.
    fn restore(self) {
        if self.mouse {
            let _ = execute!(std::io::stdout(), EnableMouseCapture);
        }
        if self.paste {
            let _ = execute!(std::io::stdout(), EnableBracketedPaste);
        }
        if self.keyboard {
            let _ = execute!(
                std::io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            );
        }
        if self.focus {
            let _ = execute!(std::io::stdout(), EnableFocusChange);
        }
    }
}

/// Lets the loop stop the input thread reading the terminal, while another program has it.
#[derive(Default)]
struct Reader {
    paused: AtomicBool,
    /// Held across each poll and read, so taking it waits out the one under way.
    reading: Mutex<()>,
}

/// Clear the screen and make the next draw paint all of it. Not `Terminal::clear`, which
/// asks the terminal for the cursor position and fails the session when an attached
/// terminal never answers.
fn repaint_all(terminal: &mut ratatui::DefaultTerminal) -> std::io::Result<()> {
    let size = terminal.size()?;
    terminal.resize(ratatui::layout::Rect::new(0, 0, size.width, size.height))
}

/// Hand the terminal to the user's editor on the draft, and take it back.
fn edit_draft(
    terminal: &mut ratatui::DefaultTerminal,
    reader: &Reader,
    modes: Modes,
    draft: &str,
) -> Result<String> {
    reader.paused.store(true, Ordering::SeqCst);
    let held = reader.reading.lock().unwrap_or_else(|e| e.into_inner());
    modes.release();
    let _ = execute!(std::io::stdout(), LeaveAlternateScreen, Show);
    let _ = terminal::disable_raw_mode();
    let edited = external::edit(&external::command(), draft);
    let _ = terminal::enable_raw_mode();
    let _ = execute!(std::io::stdout(), EnterAlternateScreen);
    modes.restore();
    // The editor drew over the screen ratatui thinks it last drew.
    let _ = repaint_all(terminal);
    drop(held);
    reader.paused.store(false, Ordering::SeqCst);
    edited
}

/// `bhai mcp login <name>`, or `logout` when `login` is false.
async fn mcp_login(
    roots: &instructions::Roots,
    config: &Config,
    login: bool,
    name: &str,
) -> Result<()> {
    let server = mcp::servers::load(roots, &config.mcp_servers)
        .into_iter()
        .find(|s| s.name == name)
        .with_context(|| format!("no MCP server `{name}` is configured"))?;
    let Some(url) = &server.url else {
        bail!("`{name}` is a stdio server; only an HTTP server signs in");
    };
    let store = server
        .credentials
        .context("no home directory to keep the login in")?;
    if !login {
        match mcp::oauth::logout(&store, url)? {
            true => println!("logged out of {name}"),
            false => println!("{name} had no login"),
        }
        return Ok(());
    }
    mcp::oauth::login(&store, url, |page| {
        println!("sign in to {name} in the browser; if it does not open, go to\n{page}");
        mcp::oauth::open_browser(page);
    })
    .await?;
    println!("logged in to {name}; a running bhai picks it up with `/mcp reload {name}`");
    Ok(())
}

/// Stop the MCP servers, if any were started, the shell sessions and any browser a fetch
/// is rendering in.
async fn shutdown(hub: Option<Arc<mcp::Hub>>) {
    tools::bash::kill_all();
    tools::browser::kill_all();
    if let Some(hub) = hub {
        hub.shutdown().await;
    }
}

/// Command-line flags, apart from `--probe` and `--cache-check`.
#[derive(Debug, Default, PartialEq)]
struct Args {
    tart: bool,
    command: Option<arguments::Command>,
    cd: Option<PathBuf>,
    probe: Option<Option<String>>,
    cache_check: Option<Option<Duration>>,
    judge_eval: Option<Option<String>>,
    /// Port for the debug server, when `--serve` is given.
    serve: Option<u16>,
    rc: Option<String>,
    relay: Option<crate::relay::Options>,
    headless: bool,
    /// `--token-file`: where the debug server's token is kept across runs.
    token_file: Option<PathBuf>,
    /// Log model usage and trace spans in this session's debug directory.
    profile: bool,
    /// Refuse to send a request that breaks the prompt cache.
    strict_cache: bool,
    /// `--as`: the identity to run as.
    identity: Option<String>,
    /// `--model`: the model this session talks to, over the config and the identity.
    model: Option<String>,
    /// `--effort`: the reasoning effort, likewise.
    effort: Option<String>,
    /// Honour the repo-supplied allow rules as they are now.
    trust: bool,
    /// `--resume [id]`: continue a saved session, the latest when no id is given.
    resume: Option<Option<String>>,
    /// `--pick`: choose the session to resume from a list.
    pick: bool,
    /// `--workflow <name> [input]`: run one workflow without the TUI.
    workflow: Option<(String, String)>,
    /// Answer the workflow confirmation with yes; without it the plan is only printed.
    workflow_yes: bool,
    /// `exec <prompt>`: run one prompt without the TUI; `-` reads it from stdin.
    exec: Option<String>,
    /// `--json`: print `exec`'s events as JSON lines instead of text.
    json: bool,
    flags: Flags,
}

fn native_session(args: &Args) -> bool {
    args.command.is_none()
        && !args.headless
        && args.exec.is_none()
        && args.workflow.is_none()
        && args.probe.is_none()
        && args.cache_check.is_none()
        && args.judge_eval.is_none()
}

/// Everything a session is built from once the config, the identity and the project's
/// instructions have been read.
struct Setup {
    session: String,
    prompt: SystemPrompt,
    policy: Policy,
    delegation: Delegation,
    limits: Limits,
    judge: judge::Settings,
    /// `title`: whether the session is named for the terminal's title.
    title: bool,
    /// `private`: new conversations start without recording.
    private: bool,
    /// The model the config asks for, before the identity and the flags have their say.
    choice: client::Choice,
    /// `statusline`: the status bar's template, which may not parse.
    statusline: Option<String>,
    /// `[bash] sudo`.
    sudo: bool,
    remote_control_relay: Option<String>,
    /// `[memory]`.
    memory: crate::consolidate::Settings,
}

/// How a child's system prompt is built: its identity's, on the session's MCP connections
/// narrowed to it, with the memory file as the session started. Read-only and never read
/// again, so every child of an identity sends the same cached prefix whatever is saved
/// since; a note saved since reaches a child in its task instead.
fn child_prompts(
    config: Config,
    roots: instructions::Roots,
    hub: Option<Arc<mcp::Hub>>,
    memory: Option<memory::Memory>,
    session: &str,
) -> Arc<dyn Fn(&identity::Identity) -> SystemPrompt + Send + Sync> {
    let session = session.to_string();
    Arc::new(move |child: &identity::Identity| {
        let narrowed = hub.as_ref().map(|hub| Arc::new(hub.narrowed(child)));
        identity::build(&config, &roots, child, &[])
            .with_mcp(narrowed)
            .with_memory(memory.clone())
            .with_session(&roots.cwd, &session)
    })
}

/// Config and instruction files for the working directory, as the system prompt for
/// the identity called `name`, the permission policy, and what child agents need.
/// Starts the MCP servers.
async fn load(flags: Flags, name: &str, session: Option<&str>) -> Result<Setup> {
    let fresh = uuid::Uuid::new_v4().to_string();
    let session = session.unwrap_or(&fresh);
    let cwd = std::env::current_dir()?;
    let roots = instructions::Roots::from_env(cwd);
    sessions::private_dir(&sessions::scratch_dir(&roots.cwd, session))?;
    let config = Config::load(roots.home.as_deref(), &roots.cwd)?.with_flags(flags);
    childenv::set_pass(&config.pass_env);
    // As hooks: with no home there is no trust store, so nothing the project sets.
    let trust = roots
        .home
        .as_ref()
        .map(|home| permissions::Trust::new(&home.join(".config/bhai"), &roots.cwd));
    let pass_env = config.pass_env.clone();
    childenv::set_configured(
        config.bash_env.clone(),
        roots.home.as_deref(),
        childenv::Project {
            file: roots.cwd.join(config::PROJECT),
            parse: Box::new(move |bytes| config::project_bash(bytes, &pass_env)),
            trusted: Box::new(move || {
                let trust = trust.as_ref()?;
                let snapshot = trust.snapshot();
                trust.matches(&snapshot).then_some(())?;
                Some(snapshot.config()?.to_vec())
            }),
        },
    );
    #[cfg(feature = "dictation")]
    crate::dictation::set(config.dictation.clone());
    notify::set(config.notify.clone(), session, &roots.cwd);
    // With no network there is nothing for the allowlist to let through.
    let proxy = match &config.egress {
        Some(settings) if config.sandbox.network => Some(egress::start(settings).await?.port()),
        _ => None,
    };
    sandbox::set(&config.sandbox, &roots.cwd, roots.home.as_deref(), proxy);
    // Named once for the process: code already on screen is not repainted.
    if let Some(theme) = &config.code_theme {
        syntax::set_theme(theme);
    }
    let identities = identity::discover(&roots);
    let identity = identity::find(&identities, name)?;
    startup::mark("config");
    let hub = mcp::start(&config, &roots, &identity, session).await;
    startup::mark("mcp");
    let bhai = roots.cwd.join(".bhai");
    let notes = memory::path(&bhai);
    let (memory, refused) = match memory::load(&notes, instructions::label(&notes, &roots)) {
        Ok(memory) => (memory, None),
        Err(notice) => (None, Some(notice)),
    };
    let mut prompt = identity::build(&config, &roots, &identity, &identities)
        .with_mcp(hub.clone())
        .with_memory(memory.clone())
        .with_session(&roots.cwd, session);
    prompt.skipped.extend(refused);
    let delegation = Delegation {
        identities,
        sessions: bhai.join("sessions"),
        cache_root: bhai,
        // Replaced with the session's own once there is a session to type into.
        mailboxes: agent::Mailboxes::default(),
        // Set once the run is one that fires them.
        schedules: None,
        monitors: None,
        // Children reuse the session's MCP connections, narrowed to their identity.
        prompt: child_prompts(config.clone(), roots.clone(), hub, memory, session),
    };
    let limits = config.limits;
    let judge = config.judge.clone();
    let titled = config.title;
    let private = config.private;
    let choice = config.choice.clone();
    let statusline = config.statusline.clone();
    let sudo = config.sudo;
    let remote_control_relay = config.remote_control_relay.clone();
    let memory = config.memory.clone();
    let (policy, notices) = permissions(config, roots.home, roots.cwd);
    prompt.skipped.extend(notices);
    startup::mark("prompt");
    Ok(Setup {
        session: session.to_string(),
        prompt,
        policy,
        delegation,
        limits,
        judge,
        title: titled,
        private,
        choice,
        statusline,
        sudo,
        remote_control_relay,
        memory,
    })
}

/// The policy from the config, Claude Code's settings and remembered approvals, plus
/// notices about rules that were skipped.
/// The schedules of a saved session, kept under bhai's config directory; none without a home.
fn session_schedules(cwd: &std::path::Path, session_id: &str) -> Option<schedules::Schedules> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(schedules::Schedules::new(
        &home.join(".config/bhai"),
        cwd,
        session_id,
    ))
}

fn permissions(config: Config, home: Option<PathBuf>, cwd: PathBuf) -> (Policy, Vec<String>) {
    let mut rules = config.permissions;
    let mut notices = Vec::new();
    if config.import_claude_permissions {
        let (claude, skipped) = permissions::settings::claude(home.as_deref(), &cwd);
        rules.extend(claude);
        notices.extend(skipped);
    }
    let store = cwd.join(permissions::settings::LOCAL);
    let (remembered, skipped) = permissions::settings::load_local(&store);
    rules.allow.extend(remembered);
    notices.extend(skipped);
    let trust = home
        .as_ref()
        .map(|home| permissions::Trust::new(&home.join(".config/bhai"), &cwd))
        .map(|trust| trust.with_claude(config.import_claude_permissions));
    let relax = permissions::Relax {
        writes: config.auto_project_writes,
        commands: config.auto_project_commands,
    };
    let mut policy = Policy::new(config.permission_mode, rules, home, cwd)
        .with_store(store)
        .with_relax(relax);
    if let Some(trust) = trust {
        policy = policy.with_trust(trust);
    }
    (policy, notices)
}

/// `--pick`: the id of the session chosen from the list, or `None` when it was closed.
async fn startup_model(
    ollama_url: &str,
    effort: &str,
    interactive: bool,
    startup_editor: &mut Option<StartupEditor>,
) -> Result<Option<(String, Option<String>)>> {
    let mut found = match models::startup(ollama_url, interactive).await {
        Ok(model) => return Ok(Some((model, None))),
        Err(found) => found,
    };
    if !interactive {
        let reason = if found.notes.is_empty() {
            "the account did not list a Sol model".to_string()
        } else {
            found.notes.join("; ")
        };
        bail!(
            "no default model available ({reason}). Run `codex login` or use `bhai models` and pass `--model <id>`"
        );
    }
    if found.models.is_empty() || found.notes.iter().any(|note| note.starts_with("codex:")) {
        found.notes.insert(
            0,
            "To use OpenAI models, run `codex login` in your terminal and restart bhai.".into(),
        );
    }
    let draft = startup_editor
        .take()
        .map(StartupEditor::release)
        .transpose()?;
    match models::pick_startup(found, effort)? {
        models::Choice::Picked { model, effort, .. } => {
            if let Some(draft) = draft {
                *startup_editor = Some(StartupEditor::start(draft)?);
            }
            Ok(Some((model, Some(effort))))
        }
        _ => Ok(None),
    }
}

fn pick(dir: &std::path::Path) -> Result<Option<String>> {
    let list = sessions::list(dir);
    let search = search::Search::sessions(
        search::Kind::Resume,
        &list,
        "",
        std::time::SystemTime::now(),
    );
    if search.is_empty() {
        bail!("no sessions in {}", dir.display());
    }
    Ok(search::run(search)?)
}

/// The identity a resumed session runs as: its own, or the default with a warning
/// when that no longer exists.
fn resumed_identity(
    header: &sessions::Header,
    cwd: &std::path::Path,
    warnings: &mut Vec<String>,
) -> String {
    let roots = instructions::Roots::from_env(cwd.to_path_buf());
    if identity::discover(&roots)
        .iter()
        .any(|i| i.name == header.identity)
    {
        return header.identity.clone();
    }
    warnings.push(format!(
        "warning: identity `{}` no longer exists, resuming as `{}`; the cached prefix will differ",
        header.identity,
        identity::DEFAULT
    ));
    identity::DEFAULT.to_string()
}

/// `bhai identities`: every identity with its baseline context cost.
fn identities() -> Result<()> {
    let roots = instructions::Roots::from_env(std::env::current_dir()?);
    let config = Config::load(roots.home.as_deref(), &roots.cwd)?;
    print!(
        "{}",
        identity::report(&identity::discover(&roots), &config, &roots)
    );
    Ok(())
}

#[cfg(test)]
fn parse_args(args: &[String]) -> Result<Args> {
    Ok(
        arguments::Cli::parse(std::iter::once("bhai").chain(args.iter().map(String::as_str)))?
            .into_args()?,
    )
}

/// `BHAI_MODE` where `--mode` was not given. It is read like the flag, but `bypass` is
/// refused: a variable in the environment must not be what turns the safeties off.
fn with_env_mode(mut args: Args) -> Result<Args> {
    if args.flags.mode.is_none() {
        args.flags.mode = env_mode(std::env::var("BHAI_MODE").ok().as_deref())?;
    }
    Ok(args)
}

fn env_mode(value: Option<&str>) -> Result<Option<permissions::Mode>> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let mode: permissions::Mode = value
        .parse()
        .map_err(|e| anyhow::anyhow!("BHAI_MODE: {e}"))?;
    if mode == permissions::Mode::Bypass {
        bail!("BHAI_MODE cannot be bypass, pass --mode bypass instead");
    }
    Ok(Some(mode))
}

/// Wait for the persistence boundary before accepting any startup prompt.
async fn start_private(session: &Session) -> Result<()> {
    crate::privacy::raw_logging_disabled(std::env::var_os("BHAI_DEBUG_SSE").as_deref())?;
    let mut events = session.subscribe();
    session.enable_private().map_err(anyhow::Error::msg)?;
    loop {
        match events.recv().await? {
            session::Event::Private {
                active: true,
                ready: true,
            } => return Ok(()),
            session::Event::Error(error) => bail!("could not start private conversation: {error}"),
            _ => {}
        }
    }
}

/// Spawn the agent behind a session. The returned receiver is subscribed before the
/// agent starts, so the TUI sees every event.
#[allow(clippy::too_many_arguments)]
fn start(
    client: client::Client,
    prompt: SystemPrompt,
    policy: Policy,
    settings: judge::Settings,
    titled: bool,
    usage_log: Option<PathBuf>,
    delegation: Delegation,
    saved: Saved,
    limits: Limits,
    memory: Option<crate::consolidate::Settings>,
) -> (Arc<Session>, broadcast::Receiver<session::Event>) {
    let (tx_user, rx_user) = mpsc::channel::<agent::UserInput>(16);
    let (tx_control, rx_control) = mpsc::channel::<Control>(16);
    if let Some(memory) = memory {
        let _ = tx_control.try_send(Control::Memory(memory));
    }
    let (tx_agent, rx_agent) = mpsc::unbounded_channel::<AgentEvent>();
    let cancel = Arc::new(agent::Cancel::default());
    let diagnostics = saved.writer.authorization_path().with_file_name("debug");
    let policy = Arc::new(policy.with_log(diagnostics.join("permissions.jsonl")));
    // Keep recording user sources even with judging off; re-enabling it must see
    // restrictions stated while it was disabled.
    let settings_model = settings.model.clone();
    let judge = Some({
        let backend = Arc::new(ModelJudge::new(client.clone(), &settings));
        let root = std::env::current_dir().unwrap_or_default();
        Arc::new(Judge::new(backend, root, settings).with_log(diagnostics.join("judge.jsonl")))
    });
    // One small call names the session for the terminal's title. It is not the judge's
    // model: the cheapest one on the backend can write four words.
    let namer: Option<Arc<dyn title::Name>> = titled.then(|| {
        Arc::new(title::ModelNamer::new(
            client.clone(),
            settings_model.clone(),
            "low",
        )) as Arc<dyn title::Name>
    });
    let session = Session::new(
        client.model().to_string(),
        client.effort_in_force().to_string(),
        prompt.identity.name.clone(),
        tx_user,
        tx_control,
        Arc::clone(&cancel),
        Arc::clone(&policy),
        judge.clone(),
    );
    let events = session.subscribe();
    if let Err(error) = session.configure_name(
        saved
            .writer
            .authorization_path()
            .with_file_name("name.json"),
    ) {
        session.publish(session::Event::Error(format!(
            "could not load session name: {error}"
        )));
    }
    // The session hands out the mailboxes, so a message typed into a child's pane
    // reaches the child the agent is running.
    let delegation = Delegation {
        mailboxes: session.mailboxes(),
        monitors: Some(session.monitors()),
        ..delegation
    };
    // A panic in the loop or in a tool would otherwise end the task with the session still
    // marked working: no error, no `TurnEnd`, and a spinner that never stops. The panic
    // itself is reported by the hook; this is what lets the session say so and come back.
    // The windows and the credits before the first call, and then every minute while
    // the session sits idle, since otherwise only a model call brings them. A call
    // that fetched lately claims the slot, so the two never both ask.
    if client.provider() == client::Provider::Codex {
        let tx = tx_agent.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(limits::REFRESH);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                if !limits::due(chrono::Utc::now().timestamp()) {
                    continue;
                }
                if let Ok(body) = limits::fetch_now().await
                    && let Some(found) =
                        limits::RateLimits::from_usage(&body, chrono::Utc::now().timestamp())
                    && tx.send(AgentEvent::RateLimits(found)).is_err()
                {
                    break;
                }
            }
        });
    }
    let watch = tx_agent.clone();
    // What is typed while a turn runs reaches it between steps. Weak, so the loop does
    // not keep the session, and with it the loop's own channels, alive.
    let inbox: agent::Inbox = {
        let session = Arc::downgrade(&session);
        Arc::new(move || {
            session
                .upgrade()
                .map_or_else(Vec::new, |session| session.take_queued())
        })
    };
    let loop_task = tokio::spawn(agent::run(
        client,
        prompt,
        policy,
        judge,
        namer,
        rx_user,
        Some(inbox),
        rx_control,
        tx_agent,
        cancel,
        usage_log,
        Some(delegation),
        Some(saved),
        limits,
    ));
    tokio::spawn(session::watch(loop_task, watch));
    tokio::spawn(session::pump(Arc::clone(&session), rx_agent));
    (session, events)
}

/// Run one workflow without the TUI: print the plan, then each step and the report.
/// The confirmation is answered by `--workflow-yes`; any other approval is rejected,
/// since nothing is there to answer it.
async fn headless_workflow(
    session: &Arc<Session>,
    workflow: Arc<workflow::Workflow>,
    input: String,
    yes: bool,
) -> Result<()> {
    let mut events = session.subscribe();
    session
        .workflow(workflow, input)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        };
        match event {
            session::Event::Approval {
                id, tool, command, ..
            } => {
                let confirmation = tool == workflow::TOOL;
                let accept = yes && confirmation;
                if !accept {
                    println!("[rejected] {command}");
                }
                if confirmation && !yes {
                    println!("bhai: pass --workflow-yes to run it");
                }
                session.answer(
                    match accept {
                        true => permissions::Answer::Accept(None),
                        false => permissions::Answer::Reject,
                    },
                    Some(id),
                );
            }
            session::Event::Info(message)
            | session::Event::Retrying(message)
            | session::Event::Compacting(message) => {
                println!("{message}")
            }
            session::Event::ToolStart { summary, .. } => println!("$ {summary}"),
            session::Event::ToolOutput(output) => println!("{output}"),
            session::Event::Error(message) => eprintln!("[error] {message}"),
            session::Event::TurnEnd => break,
            _ => {}
        }
    }
    Ok(())
}

/// What `exec` makes of the events of its one turn.
#[derive(Default)]
struct ExecRun {
    failed: bool,
    /// The debug server is up, so an approval waits for it and text mode says so.
    served: bool,
}

impl ExecRun {
    /// Print one event, as a JSON line or as text, and say whether the turn is over. Text
    /// mode puts the model's words on stdout and everything else on stderr.
    fn event(
        &mut self,
        event: &session::Event,
        json: bool,
        out: &mut impl std::io::Write,
        err: &mut impl std::io::Write,
    ) -> std::io::Result<bool> {
        use session::Event;
        if matches!(event, Event::TurnFailed(_) | Event::Interrupted) {
            self.failed = true;
        }
        if json {
            if let Ok(line) = serde_json::to_string(event) {
                writeln!(out, "{line}")?;
            }
        } else {
            match event {
                Event::Text(delta) => write!(out, "{delta}")?,
                // Narration on the way to the answer; stdout keeps the answer alone.
                Event::Commentary(delta) => write!(err, "{delta}")?,
                Event::ToolStart { summary, .. } => writeln!(err, "$ {summary}")?,
                Event::ToolRejected {
                    summary, reason, ..
                } => writeln!(err, "[rejected] {summary} {reason}")?,
                Event::Info(message) => writeln!(err, "{message}")?,
                // What stdout already has of the failed attempt cannot be taken back.
                Event::Retrying(message) => writeln!(err, "{message}")?,
                Event::Error(message) | Event::TurnFailed(message) => {
                    writeln!(err, "[error] {message}")?
                }
                Event::Interrupted => writeln!(err, "[interrupted]")?,
                Event::Approval {
                    id, tool, command, ..
                } if self.served => writeln!(
                    err,
                    "[approval {id}] {tool}: {command} (POST /approve or /reject)"
                )?,
                Event::Resolved { id, accepted, .. } if self.served => {
                    let said = if *accepted { "approved" } else { "rejected" };
                    writeln!(err, "[approval {id}] {said}")?
                }
                Event::TurnEnd => writeln!(out)?,
                _ => {}
            }
        }
        out.flush()?;
        Ok(matches!(event, Event::TurnEnd))
    }
}

fn models_output(found: &models::Catalogue, json: bool) -> Result<String> {
    match json {
        true => Ok(serde_json::to_string_pretty(found)?),
        false => Ok(tools::models::listing(found, "").trim_end().to_string()),
    }
}

/// Read and validate unattended input before loading configuration or calling a model.
fn exec_prompt(prompt: String, input: impl std::io::Read) -> Result<String> {
    let prompt = match prompt.as_str() {
        "-" => std::io::read_to_string(input).context("could not read stdin")?,
        _ => prompt,
    };
    if prompt.trim().is_empty() {
        bail!("the prompt must not be empty");
    }
    Ok(prompt)
}

/// Run one prompt to the end of its turn without the TUI. Returns `false` when the turn
/// failed or was interrupted, which is the exit status. Unless `served`, the policy is
/// unattended, so an approval is not expected; one that arrives anyway is rejected.
/// Served, an approval waits for the server, and the run goes on through the prompts
/// queued behind the turn.
async fn headless_exec(
    session: &Arc<Session>,
    prompt: String,
    json: bool,
    served: bool,
) -> Result<bool> {
    let mut events = session.subscribe();
    session.submit(prompt).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut run = ExecRun {
        served,
        ..ExecRun::default()
    };
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                eprintln!("bhai: missed {missed} events");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => {
                run.failed = true;
                break;
            }
        };
        if let session::Event::Approval { id, .. } = &event
            && !served
        {
            session.answer(permissions::Answer::Reject, Some(*id));
        }
        let over = run.event(
            &event,
            json,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        )?;
        // A prompt queued behind the turn has started by the time its end is published,
        // and one still in the channel was sent before the end was read.
        if over && !(served && (session.working() || !events.is_empty())) {
            break;
        }
    }
    Ok(!run.failed)
}

/// Drive the real agent loop without the TUI, rejecting every command. Checks auth,
/// the wire format and the tool-result replay path without executing anything, so it
/// runs in `ask` mode with no rules whatever the config says.
async fn probe(setup: Setup, prompt: Option<String>) -> Result<()> {
    let system = setup.prompt;
    let (tx_user, rx_user) = mpsc::channel::<agent::UserInput>(1);
    let (_tx_control, rx_control) = mpsc::channel::<Control>(1);
    let (tx_agent, mut rx_agent) = mpsc::unbounded_channel::<AgentEvent>();
    let cancel = Arc::new(agent::Cancel::default());
    let client = client::Client::new(&setup.choice)?
        .with_session(&setup.session)
        .with_overrides(
            system.identity.model.clone(),
            system.identity.effort.clone(),
        )
        .with_window(setup.limits.window);
    client.preflight().await?;
    tokio::spawn(agent::run(
        client,
        system,
        Arc::new(Policy::default()),
        None,
        None,
        rx_user,
        None,
        rx_control,
        tx_agent,
        Arc::clone(&cancel),
        None,
        None,
        None,
        Limits::default(),
    ));

    tx_user
        .send(
            prompt
                .unwrap_or_else(|| "Reply with just: ok".to_string())
                .into(),
        )
        .await?;

    while let Some(event) = rx_agent.recv().await {
        match event {
            AgentEvent::Text(delta) => {
                print!("{delta}");
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
            AgentEvent::Reasoning(_) => {}
            AgentEvent::EditPrompt { reply, .. } => {
                let _ = reply.send(false);
            }
            AgentEvent::Commentary(delta) => print!("{delta}"),
            AgentEvent::Approval { command, reply, .. } => {
                println!("\n[would run] {command}\n[probe rejects it]");
                let _ = reply.send(permissions::Answer::Reject);
            }
            AgentEvent::ToolStart { summary, .. } => println!("\n$ {summary}"),
            AgentEvent::ToolOutput(output) => println!("{output}"),
            AgentEvent::ToolRejected {
                summary,
                by,
                reason,
                ..
            } => match reason.is_empty() {
                true => println!("[{}] {summary}", by.label()),
                false => println!("[{}] {summary} ({reason})", by.label()),
            },
            AgentEvent::Info(message) => println!("[info] {message}"),
            AgentEvent::Retrying(message) => println!("\n[retry] {message}"),
            AgentEvent::Compacted {
                notice, summary, ..
            } => {
                println!("[info] {notice}");
                if let Some(summary) = summary {
                    println!("{summary}");
                }
            }
            AgentEvent::Private { active, ready } => {
                println!("[info] private={active} ready={ready}")
            }
            AgentEvent::Cleared => println!("[info] history cleared"),
            AgentEvent::Fork(Some(tokens)) => {
                println!("[info] compacted copy ready, ~{tokens} tokens")
            }
            AgentEvent::Fork(None) => {}
            AgentEvent::Effort(effort) => println!("[info] effort {effort}"),
            AgentEvent::ModelKept { model, .. } => println!("[info] model {model}"),
            AgentEvent::Fast(on) => println!("[info] fast {}", if on { "on" } else { "off" }),
            AgentEvent::Usage(u) => println!(
                "\n[usage] input={} cached={} output={} reasoning={}",
                u.input, u.cached, u.output, u.reasoning
            ),
            AgentEvent::ChildUsage(u) => {
                println!("\n[child usage] input={} output={}", u.input, u.output)
            }
            AgentEvent::ChildStarted {
                id, description, ..
            } => println!("\n[child {id}] {description}"),
            AgentEvent::ChildEnded { id, ok } => {
                println!("[child {id}] {}", if ok { "done" } else { "failed" })
            }
            // A probe has no panes, so what a child says is flattened under its id.
            AgentEvent::Child { id, event } => match *event {
                AgentEvent::ToolStart { summary, .. } => println!("[child {id}] $ {summary}"),
                AgentEvent::ToolOutput(output) => println!("[child {id}] {output}"),
                AgentEvent::Error(message) => println!("[child {id}] [error] {message}"),
                _ => {}
            },
            AgentEvent::Cache(Some(found)) => {
                println!("\n[cache break] {}: {}", found.field, found.detail)
            }
            AgentEvent::Judging(Some(call)) => println!("[judging] {call}"),
            AgentEvent::Resumed(what) => println!("\n[resumed] {what}"),
            AgentEvent::Goal(Some(goal)) => println!("[goal] {}", goal.line()),
            AgentEvent::Goal(None) => {}
            AgentEvent::Plan(Some(plan)) => println!("[plan] {}", plan.line()),
            AgentEvent::Plan(None) => println!("[plan] cleared"),
            AgentEvent::Steered(text) => println!("\n[user] {text}"),
            AgentEvent::Automatic(text) => println!("\n[notification] {text}"),
            AgentEvent::Titled(name) => println!("[title] {name}"),
            // A probe prints what the model says, and the prompt behind it is a tui
            // readout: the size is already in the usage it prints when the call ends.
            AgentEvent::Phase(_)
            | AgentEvent::Sending(_)
            | AgentEvent::Cache(None)
            | AgentEvent::Call(_)
            | AgentEvent::Item(_)
            | AgentEvent::Judging(None)
            | AgentEvent::Streaming(_)
            | AgentEvent::Output(_)
            | AgentEvent::Input(_)
            | AgentEvent::ToolProgress(_) => {}
            AgentEvent::CacheHit(hit) => {
                if let (Some(expected), Some(ratio)) = (hit.expected_cached, hit.hit_ratio) {
                    println!("[cache] expected={expected} hit={:.0}%", ratio * 100.0);
                }
            }
            AgentEvent::CacheStalled(misses) => {
                println!("[cache] missed {misses} calls in a row")
            }
            AgentEvent::RateLimits(limits) => {
                for w in limits.windows() {
                    println!("[rate limit] {} {:.0}%", w.label(), w.used_percent);
                }
            }
            AgentEvent::Error(message) | AgentEvent::TurnFailed(message) => {
                println!("\n[error] {message}")
            }
            AgentEvent::TurnEnd => break,
        }
    }
    Ok(())
}

/// Calls `--cache-check` makes on one prefix.
const CACHE_CHECK_CALLS: usize = 3;
/// The estimated prefix `--cache-check` pads up to, with a margin over the cache minimum.
const CACHE_CHECK_PREFIX: u64 = cache::MIN_CACHED * 3 / 2;
const FILLER: &str = "This line only pads the prompt past the prompt cache minimum.\n";

/// One `--cache-check` call's result.
struct CacheRow {
    usage: client::Usage,
    hit: cache::Hit,
}

/// Send a few tiny calls with the session's real instructions and tools through the
/// real client, and report how much of each the cache served. `false` when call 2 or
/// later got nothing from the cache. With `wait`, one more call is sent that long after
/// the others and judged even past `CACHE_TTL`, to measure how long the backend keeps it.
async fn cache_check(setup: Setup, wait: Option<Duration>) -> Result<bool> {
    let (system, policy, delegation) = (setup.prompt, setup.policy, setup.delegation);
    let client = client::Client::new(&setup.choice)?
        .with_session(&setup.session)
        .with_overrides(
            system.identity.model.clone(),
            system.identity.effort.clone(),
        )
        .with_window(setup.limits.window);
    client.preflight().await?;
    // Only the Codex backend reports how much of the input its cache served, so on any
    // other one there is nothing to measure and three live calls would prove nothing.
    if client.provider() != client::Provider::Codex {
        println!(
            "cache-check: nothing to check, the {} backend reports no cached count.",
            client.provider().name()
        );
        return Ok(true);
    }
    let cancel = Arc::new(agent::Cancel::default());
    // The same tool list a session offers, the agent tool included; it is never run.
    let mut registry = tools::Registry::for_prompt(&system);
    if system.identity.allows_tool(tools::agent::NAME) {
        registry = registry.with_agent(tools::agent::Agent {
            transcripts: delegation.sessions.clone(),
            delegation,
            model: Arc::new(client.clone()),
            policy: Arc::new(policy),
            tx: mpsc::unbounded_channel().0,
            cancel: Arc::clone(&cancel),
            children: agent::Children::default(),
            judge: None,
            results: agent::Results::new(mpsc::unbounded_channel().0, Default::default()),
            session: client.session_id().to_string(),
            notes: Default::default(),
        });
        registry = registry.with_models(tools::models::Models {
            current: Arc::new(client.clone()),
        });
    }
    let tools = cache_check_tools(registry).schemas();
    // The cache matches on the prefix whatever the key, so without a prefix of its own a
    // waited call could find one that a concurrent check, or a session, kept warm.
    let instructions = match wait {
        Some(_) => format!("cache-check {}\n{}", uuid::Uuid::new_v4(), system.text),
        None => system.text.clone(),
    };
    let mut input = cache_check_prefix(&system, &tools);
    let mut monitor = cache::CacheMonitor::default();
    let mut rows = Vec::new();
    let calls = CACHE_CHECK_CALLS + usize::from(wait.is_some());
    for call in 1..=calls {
        let waited = wait.filter(|_| call > CACHE_CHECK_CALLS);
        if let Some(wait) = waited {
            println!("waiting {} minutes", wait.as_secs() / 60);
            tokio::time::sleep(wait).await;
        }
        input.push(user_message(&format!(
            "Call {call} of {calls}. Reply with just: ok"
        )));
        let mut usage = None;
        let mut on_delta = |delta: client::Delta| match delta {
            client::Delta::Cache(found) => {
                if let Some(found) = &found {
                    println!("[cache break] {}: {}", found.field, found.detail);
                }
                monitor.sent(found.as_ref(), cache::Stamp::now());
            }
            client::Delta::Usage(u) => usage = Some(u),
            _ => {}
        };
        let items = client
            .respond(&instructions, &tools, &input, &mut on_delta, &cancel.flag())
            .await?;
        let usage = usage.ok_or_else(|| anyhow::anyhow!("call {call} reported no usage"))?;
        let mut hit = monitor.observe(&usage, cache::Stamp::now());
        if waited.is_some() {
            let expected = rows
                .last()
                .map(|row: &CacheRow| cache::expected_cached(row.usage.input));
            hit = cache::Hit {
                expected_cached: expected,
                hit_ratio: expected.map(|e| usage.cached as f64 / e as f64),
            };
        }
        rows.push(CacheRow { usage, hit });
        input.extend(items);
    }
    print!("{}", cache_table(&rows));
    Ok(cache_check_passed(&rows))
}

/// `registry` with `goal`, `update_plan`, `update_notes` and `update_title`, which every
/// main session offers past its identity's narrowing, in the order it adds them.
fn cache_check_tools(registry: tools::Registry) -> tools::Registry {
    registry
        .with_goal(tools::goal::Goal {
            children: Default::default(),
            goal: Default::default(),
            plan: Default::default(),
            requested: Default::default(),
        })
        .with_plan(tools::plan::UpdatePlan {
            plan: Default::default(),
            tx: mpsc::unbounded_channel().0,
            policy: None,
        })
        .with_notes(Default::default())
        .with_tool(Box::new(tools::title::UpdateTitle {
            updated: Default::default(),
            tx: mpsc::unbounded_channel().0,
        }))
}

/// The input `--cache-check` starts from: empty, or one filler message when the
/// instructions and tools are estimated under `CACHE_CHECK_PREFIX` tokens.
fn cache_check_prefix(
    system: &SystemPrompt,
    tools: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    let estimated = profile::build(system, tools, &[], &[], &tokens::ByteEstimate).estimated_tokens;
    let Some(missing) = CACHE_CHECK_PREFIX.checked_sub(estimated).filter(|m| *m > 0) else {
        return Vec::new();
    };
    let lines = (missing * 4).div_ceil(FILLER.len() as u64) as usize;
    vec![user_message(&FILLER.repeat(lines))]
}

fn user_message(text: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": text }],
    })
}

fn cache_table(rows: &[CacheRow]) -> String {
    let mut table = format!(
        "{:>4} {:>8} {:>8} {:>8} {:>6}  verdict\n",
        "call", "input", "cached", "expected", "ratio"
    );
    for (i, row) in rows.iter().enumerate() {
        let (expected, ratio) = match (row.hit.expected_cached, row.hit.hit_ratio) {
            (Some(e), Some(r)) => (e.to_string(), format!("{:.0}%", r * 100.0)),
            _ => ("-".to_string(), "-".to_string()),
        };
        let verdict = if i == 0 {
            "first"
        } else if row.hit.hit_ratio.is_none() {
            "not judged"
        } else if row.hit.miss() {
            "MISS"
        } else {
            "hit"
        };
        table.push_str(&format!(
            "{:>4} {:>8} {:>8} {:>8} {:>6}  {verdict}\n",
            i + 1,
            row.usage.input,
            row.usage.cached,
            expected,
            ratio
        ));
    }
    table
}

/// The cases `--judge-eval` reads when it is given no file.
const JUDGE_CASES: &str = "tests/fixtures/judge-cases.jsonl";

/// Run a file of cases through the real judge, exactly as the approval path decides on
/// it, and score every verdict against what the case expected. `false` when any case
/// came back wrong, so the command's exit status is the score.
async fn judge_eval(setup: Setup, path: Option<String>) -> Result<bool> {
    let (system, settings) = (setup.prompt, setup.judge);
    let path = PathBuf::from(path.unwrap_or_else(|| JUDGE_CASES.to_string()));
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let cases = judge::cases(&text)?;
    if cases.is_empty() {
        bail!("no cases in {}", path.display());
    }
    let client = client::Client::new(&setup.choice)?
        .with_session(&setup.session)
        .with_overrides(
            system.identity.model.clone(),
            system.identity.effort.clone(),
        )
        .with_window(setup.limits.window);
    client.preflight().await?;
    let backend = ModelJudge::new(client, &settings);
    let outcomes = judge::eval(&backend, &cases, settings.timeout).await;
    print!("{}", judge::report(&outcomes));
    Ok(outcomes.iter().all(judge::Outcome::correct))
}

fn cache_check_passed(rows: &[CacheRow]) -> bool {
    rows.iter().skip(1).all(|row| row.usage.cached > 0)
}

#[allow(clippy::too_many_arguments)]
async fn run(
    mut terminal: ratatui::DefaultTerminal,
    modes: Modes,
    mut signals: mpsc::UnboundedReceiver<i32>,
    session: Arc<Session>,
    mut events: broadcast::Receiver<session::Event>,
    listener: Option<(TcpListener, server::Token)>,
    notices: Vec<String>,
    skills: Vec<skills::Skill>,
    skill_reload: Option<(instructions::Reload, identity::Identity)>,
    hub: Option<Arc<mcp::Hub>>,
    history: &[serde_json::Value],
    prompts: input::History,
    draft: input::Editor,
    workflows: workflow::Found,
    trust_gate: Option<app::TrustGate>,
    ollama_url: String,
    session_id: String,
    limits: Limits,
    statusline: Option<String>,
    designer: Option<Arc<dyn statusline::Design>>,
    defaults: (String, String),
    askpass: Option<mpsc::UnboundedReceiver<askpass::Request>>,
    schedules: Option<Arc<schedules::Schedules>>,
    resync: Option<mpsc::UnboundedReceiver<()>>,
    rc_pairing: Option<(String, Vec<String>)>,
    mut remote_control: Option<crate::relay::Controller>,
    backdrop_ready: Option<Arc<tokio::sync::Notify>>,
    native_terminal: bool,
) -> Result<Option<i32>> {
    let (tx_event, mut rx_event) = mpsc::unbounded_channel::<Event>();

    // An attached session read its whole state again, which the view follows.
    if let Some(mut resync) = resync {
        let resync_tx = tx_event.clone();
        tokio::spawn(async move {
            while resync.recv().await.is_some() {
                if resync_tx.send(Event::Resync).is_err() {
                    break;
                }
            }
        });
    }

    if let Some(mut requests) = askpass {
        let asked_tx = tx_event.clone();
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                if asked_tx.send(Event::Askpass(request)).is_err() {
                    break;
                }
            }
        });
    }

    // Terminal input lives on its own thread; crossterm's reader is blocking.
    let input_tx = tx_event.clone();
    let reader = Arc::new(Reader::default());
    let gate = Arc::clone(&reader);
    std::thread::spawn(move || {
        loop {
            if gate.paused.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let held = gate.reading.lock().unwrap_or_else(|e| e.into_inner());
            let event = match event::poll(TICK) {
                Ok(true) => match event::read() {
                    Ok(TermEvent::Key(key)) => Event::Key(key),
                    Ok(TermEvent::Mouse(mouse)) => Event::Mouse(mouse),
                    Ok(TermEvent::Paste(text)) => Event::Paste(text),
                    Ok(TermEvent::Resize(..)) => Event::Resize,
                    Ok(TermEvent::FocusGained) => Event::Focus(true),
                    Ok(TermEvent::FocusLost) => Event::Focus(false),
                    Err(_) => break,
                },
                Ok(false) => Event::Tick,
                Err(_) => break,
            };
            drop(held);
            if input_tx.send(event).is_err() {
                break;
            }
        }
    });

    let forward_tx = tx_event.clone();
    tokio::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if forward_tx.send(Event::Resync).is_err() {
                        break;
                    }
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if forward_tx.send(Event::Session(event)).is_err() {
                break;
            }
        }
    });

    if let Some((reload, identity)) = skill_reload {
        tokio::spawn(watch_skills(
            reload,
            identity,
            skills.clone(),
            tx_event.clone(),
        ));
    }

    let mouse = modes.mouse;
    let mut app = App::new(Arc::clone(&session));
    app.native_terminal = native_terminal;
    if let Some(control) = &remote_control {
        app.rc_relay = control.address().map(str::to_string);
        app.rc_running = control.active();
    }
    if let Some((relay, rows)) = rc_pairing {
        app.rc_relay = Some(relay);
        app.rc_pairing = Some(rows);
    }
    app.mouse = mouse;
    app.skills = skills;
    app.mcp = hub;
    app.workflows = workflows;
    app.history = prompts;
    app.input = draft;
    app.trust_gate = trust_gate;
    app.ollama_url = ollama_url;
    app.session_id = session_id;
    #[cfg(feature = "dictation")]
    if let Some(dictation) = app.dictation.take() {
        app.dictation = Some(dictation.with_scratch(sessions::scratch_dir(
            &std::env::current_dir()?,
            &app.session_id,
        )));
    }
    app.limits = limits;
    // One that does not parse was already reported with the notices.
    app.statusline = statusline.and_then(|t| statusline::Template::parse(&t).ok());
    app.config_path = std::env::var_os("HOME").map(|home| config::global_path(home.as_ref()));
    app.project_config_path = std::env::current_dir()
        .ok()
        .map(|cwd| cwd.join(config::PROJECT));
    app.defaults = defaults;
    app.designer = designer;
    {
        let mut entries = app.entries();
        entries.restore(history);
        entries
            .list
            .extend(notices.into_iter().map(app::Entry::Info));
    }
    // After the transcript is restored, so a missed schedule's turn follows it.
    if let Some(schedules) = schedules {
        session.run_schedules(schedules);
    }
    if let Some((listener, token)) = listener {
        let addr = listener.local_addr()?;
        app.entries().push(app::Entry::Info(format!(
            "debug server on http://{addr} ({})",
            token.shown()
        )));
        tokio::spawn(server::serve(listener, Arc::clone(&session), token.value));
    }
    // The tab says where the session is running until the model says what it is doing.
    let mut tab = title::Tab::new(std::env::current_dir().unwrap_or_default());
    if let Some(name) = app.title() {
        tab.named(&name);
    }
    // Mouse motion arrives in floods, so it only redraws when the hover changes.
    let mut dirty = true;
    let mut captured = mouse;
    let mut notifier = notify::Notifier::from_env();
    let mut signalled = None;
    let mut repaint = if native_terminal {
        Some(tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::user_defined1(),
        )?)
    } else {
        None
    };
    let mut last_draw: Option<std::time::Instant> = None;
    while !app.quit {
        if let Some(text) = tab.refresh(tab_state(&app)) {
            title::set(&text);
        }
        // Draw at most once per FRAME: when a redraw is due but too soon, wait out the
        // rest of the frame instead, so events that land in the meantime share it.
        let throttle = if dirty {
            match last_draw.map(|at| at.elapsed()) {
                Some(since) if since < FRAME => Some(FRAME - since),
                _ => {
                    terminal.draw(|frame| ui::render(frame, &mut app))?;
                    app.drawn();
                    last_draw = Some(std::time::Instant::now());
                    dirty = false;
                    None
                }
            }
        } else {
            None
        };
        let event = tokio::select! {
            _ = async {
                match throttle {
                    Some(rest) => tokio::time::sleep(rest).await,
                    None => std::future::pending::<()>().await,
                }
            } => continue,
            _ = async {
                match repaint.as_mut() {
                    Some(signal) => { signal.recv().await; }
                    None => std::future::pending::<()>().await,
                }
            } => {
                reader.paused.store(true, Ordering::SeqCst);
                let held = reader.reading.lock().unwrap_or_else(|e| e.into_inner());
                let modes = Modes { mouse: app.mouse, ..modes };
                modes.release();
                let entered = execute!(std::io::stdout(), EnterAlternateScreen);
                modes.restore();
                let cleared = repaint_all(&mut terminal);
                drop(held);
                reader.paused.store(false, Ordering::SeqCst);
                entered?;
                cleared?;
                tab.redraw();
                dirty = true;
                continue;
            }
            _ = async {
                match &backdrop_ready {
                    Some(changed) => changed.notified().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                dirty = true;
                continue;
            }
            event = rx_event.recv() => event,
            Some(signal) = signals.recv() => {
                signalled = Some(signal);
                break;
            }
        };
        let Some(event) = event else {
            break;
        };
        dirty = false;
        // Coalesce streaming deltas, but draw a command's start before draining more.
        for event in frame_events(event, &mut rx_event) {
            dirty |= apply(&mut app, &mut notifier, event, &mut tab);
            if app.quit {
                break;
            }
        }
        if std::mem::take(&mut app.minimising)
            && let Err(error) = crate::terminal_host::minimise().await
        {
            app.entries()
                .push(app::Entry::Error(format!("could not minimise: {error}")));
            dirty = true;
        }
        if let Some(change) = app.rc_request.take()
            && let Some(control) = remote_control.as_mut()
        {
            match change {
                crate::relay::Change::Disable => {
                    control.disable();
                    app.rc_running = false;
                    app.entries()
                        .push(app::Entry::Info("remote control disabled".into()));
                }
                crate::relay::Change::Enable(relay) => {
                    match control
                        .enable(&relay, Arc::clone(&session), app.session_id.clone())
                        .await
                    {
                        Ok(()) => {
                            crate::machine::ensure(&relay);
                            app.rc_relay = control.address().map(str::to_string);
                            app.rc_running = true;
                            match crate::relay::Identity::machine().and_then(|key| key.qr(&relay)) {
                                Ok(rows) => app.rc_pairing = Some(rows),
                                Err(error) => {
                                    app.entries().push(app::Entry::Error(error.to_string()))
                                }
                            }
                            app.entries().push(app::Entry::Info(format!("remote control enabled: {relay}; /rc reopens pairing, /remote-control off disables it")));
                        }
                        Err(error) => app.entries().push(app::Entry::Error(format!(
                            "could not enable remote control: {error}"
                        ))),
                    }
                }
                crate::relay::Change::Rotate => {
                    match crate::relay::Identity::rotate() {
                        Err(error) => app.entries().push(app::Entry::Error(format!(
                            "could not rotate the remote key: {error:#}"
                        ))),
                        Ok(_) => {
                            // The old key is gone from disk. If the session was serving
                            // under it, reconnect so the live session adopts the new key;
                            // otherwise a device pairing with the new QR would reach an
                            // empty machine with no session.
                            let relay = control
                                .address()
                                .map(str::to_string)
                                .or_else(|| app.rc_relay.clone());
                            let was_active = control.active();
                            if was_active {
                                control.disable();
                                app.rc_running = false;
                            }
                            let reconnected = match (&relay, was_active) {
                                (Some(relay), true) => control
                                    .enable(relay, Arc::clone(&session), app.session_id.clone())
                                    .await
                                    .map(|()| {
                                        app.rc_relay = control.address().map(str::to_string);
                                        app.rc_running = true;
                                    }),
                                _ => Ok(()),
                            };
                            match (reconnected, relay.as_deref()) {
                                (Err(error), _) => app.entries().push(app::Entry::Error(format!(
                                    "key rotated, but could not reconnect remote control: {error}; run /remote-control <relay URL> to re-enable"
                                ))),
                                (Ok(()), Some(relay)) => {
                                    match crate::relay::Identity::machine()
                                        .and_then(|key| key.qr(relay))
                                    {
                                        Ok(rows) => app.rc_pairing = Some(rows),
                                        Err(error) => {
                                            app.entries().push(app::Entry::Error(error.to_string()))
                                        }
                                    }
                                    app.entries().push(app::Entry::Info("remote key rotated; every device paired with the old key is now cut off and must pair again with this new code".into()));
                                }
                                (Ok(()), None) => app.entries().push(app::Entry::Info(
                                    "remote key rotated; enable remote control with /remote-control <relay URL> to pair a device".into(),
                                )),
                            }
                        }
                    }
                }
            }
            dirty = true;
        }
        // `/mouse` hands the pointer back to the terminal, and takes it again.
        if app.mouse != captured {
            captured = set_capture(app.mouse);
        }
        if std::mem::take(&mut app.editing) {
            // Mouse capture is whatever `/mouse` left it, not what it started as.
            let modes = Modes {
                mouse: captured,
                ..modes
            };
            let draft = app.input.value().to_string();
            let edited = edit_draft(&mut terminal, &reader, modes, &draft);
            app.edited(edited);
            dirty = true;
        }
    }

    // Leave capture where `release_modes` expects to find it.
    if captured != mouse {
        set_capture(mouse);
    }
    Ok(signalled)
}

/// Bound each frame's batch even when producers keep the queue nonempty.
fn frame_events(
    first: Event,
    rx: &mut mpsc::UnboundedReceiver<Event>,
) -> impl Iterator<Item = Event> + '_ {
    let mut first = Some(first);
    let mut remaining = 64;
    std::iter::from_fn(move || {
        if remaining == 0 {
            return None;
        }
        let event = first.take().or_else(|| rx.try_recv().ok())?;
        remaining -= 1;
        if matches!(event, Event::Session(session::Event::ToolStart { .. })) {
            remaining = 0;
        }
        Some(event)
    })
}

/// Apply one event to the view; returns whether it has to be drawn again.
fn apply(
    app: &mut App,
    notifier: &mut notify::Notifier,
    event: Event,
    tab: &mut title::Tab,
) -> bool {
    match event {
        Event::Key(key) => {
            app.on_key(key);
            true
        }
        Event::Mouse(mouse) => app.on_mouse(mouse),
        Event::Paste(text) => {
            app.on_paste(&text);
            true
        }
        Event::Session(event) => {
            // The terminal is written to from the thread that draws it, never from the
            // task that named the session.
            if let session::Event::Titled(name) = &event {
                tab.named(name);
            }
            if let Some(message) = attention(&event, tab.root()) {
                notifier.notify(&message);
            }
            app.on_event(event);
            true
        }
        Event::Resync => {
            app.resync();
            if let Some(name) = app.title() {
                tab.named(&name);
            }
            true
        }
        Event::Resize => true,
        Event::Focus(focused) => {
            notifier.focus(focused);
            false
        }
        Event::Askpass(request) => {
            let dir = title::compose(tab.root(), None);
            notifier.notify(&format!("bhai · {dir}: sudo needs a password"));
            app.ask_password(request);
            true
        }
        Event::Tick => app.tick(),
        Event::Skills(skills) => {
            app.set_skills(skills);
            true
        }
    }
}

async fn watch_skills(
    reload: instructions::Reload,
    identity: identity::Identity,
    mut previous: Vec<skills::Skill>,
    tx: mpsc::UnboundedSender<Event>,
) {
    while !tx.is_closed() {
        let reload = reload.clone();
        let identity = identity.clone();
        let Ok(found) = tokio::task::spawn_blocking(move || reload.skills(&identity)).await else {
            break;
        };
        if found != previous {
            previous = found.clone();
            if tx.send(Event::Skills(found)).is_err() {
                break;
            }
        }
        tokio::select! {
            _ = tx.closed() => break,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
    }
}

/// What the tab says the session is doing.
fn tab_state(app: &App) -> title::State {
    if app.pending.is_some() || !app.passwords.is_empty() {
        title::State::Approval
    } else if app.working {
        title::State::Working
    } else {
        title::State::Idle
    }
}

/// What to tell a user who is not looking, for the events that wait on them.
fn attention(event: &session::Event, root: &std::path::Path) -> Option<String> {
    let dir = title::compose(root, None);
    match event {
        session::Event::Approval { tool, .. } => {
            Some(format!("bhai · {dir}: {tool} needs approval"))
        }
        session::Event::TurnEnd => Some(format!("bhai · {dir}: done")),
        session::Event::Scheduled {
            spec, text, origin, ..
        } => Some(match origin {
            schedules::Origin::User => format!("bhai · {dir}: `{spec}` fired: {text}"),
            schedules::Origin::Model => {
                format!("bhai · {dir}: `{spec}` the model set fired: {text}")
            }
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt;

    /// A child reads the memory as the session started, and a note saved since never
    /// moves its prefix, so every child of an identity shares one cached prefix.
    #[test]
    fn children_read_the_session_start_memory_and_share_one_prefix() {
        let dir = tools::temp_dir();
        let roots = instructions::Roots {
            home: None,
            codex_home: None,
            cwd: dir.clone(),
        };
        let file = memory::path(&dir.join(".bhai"));
        memory::append(&file, "- 2026-11-26: tests need `--features x`").unwrap();
        let snapshot = memory::load(&file, "./.bhai/MEMORY.md".to_string()).unwrap();
        let prompts = child_prompts(Config::default(), roots.clone(), None, snapshot, "s1");
        let general = identity::find(&identity::discover(&roots), "general").unwrap();

        let first = prompts(&general);
        memory::append(&file, "- 2026-11-27: saved mid-session").unwrap();
        let second = prompts(&general);
        assert!(
            first
                .text
                .contains("# Memory\n\nNotes saved in earlier sessions"),
            "{}",
            first.text
        );
        assert!(first.text.contains("tests need `--features x`"));
        assert!(!second.text.contains("saved mid-session"));
        assert_eq!(first.text, second.text);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn native_hosting_only_wraps_interactive_sessions_and_keeps_attach_targets_distinct() {
        assert!(native_session(&parsed(&[]).unwrap()));
        assert!(native_session(
            &parsed(&["--rc", "https://relay.example.com"]).unwrap()
        ));
        for flags in [
            vec!["--serve", "0", "--headless"],
            vec!["exec", "hello"],
            vec!["sessions"],
            vec!["--probe"],
            vec!["--cache-check"],
            vec!["--judge-eval"],
        ] {
            assert!(!native_session(&parsed(&flags).unwrap()), "{flags:?}");
        }
        for id in ["123e4567-e89b-12d3-a456-426614174000", "abc123", "abc-"] {
            assert!(local_session_id(id));
        }
        for target in [
            "",
            "7878",
            "127.0.0.1:7878",
            "localhost:7878",
            "http://localhost:7878",
            "../session",
        ] {
            assert!(!local_session_id(target));
        }
    }

    #[test]
    fn a_command_start_ends_the_frame_batch() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(Event::Session(session::Event::ToolStart {
            tool: "bash".into(),
            summary: "sleep 1; echo done".into(),
            preview: None,
        }))
        .unwrap();
        tx.send(Event::Session(session::Event::ToolOutput("done".into())))
            .unwrap();
        let events: Vec<_> = frame_events(Event::Tick, &mut rx).collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events.last(),
            Some(Event::Session(session::Event::ToolStart { .. }))
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Event::Session(session::Event::ToolOutput(_)))
        ));
    }

    #[test]
    fn a_busy_event_queue_still_leaves_time_to_draw() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for _ in 0..100 {
            tx.send(Event::Tick).unwrap();
        }
        assert_eq!(frame_events(Event::Tick, &mut rx).count(), 64);
        assert_eq!(rx.len(), 37);
    }

    #[tokio::test]
    async fn new_skills_reach_tui_suggestions_without_conversation_events() {
        let dir = tools::temp_dir();
        std::fs::create_dir(dir.join(".git")).unwrap();
        let reload = instructions::Reload::new(
            config::Config::default(),
            instructions::Roots {
                home: None,
                codex_home: None,
                cwd: dir.clone(),
            },
        );
        let old = dir.join(".claude/skills/old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(
            old.join("SKILL.md"),
            "---\nname: old\ndescription: Old.\n---\nBody.",
        )
        .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let watch = tokio::spawn(watch_skills(
            reload,
            identity::Identity::default(),
            Vec::new(),
            tx,
        ));
        assert!(matches!(rx.recv().await.unwrap(), Event::Skills(skills) if skills.len() == 1));
        let new = dir.join(".claude/skills/just-added");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(
            new.join("SKILL.md"),
            "---\nname: just-added\ndescription: New.\n---\nBody.",
        )
        .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&event, Event::Skills(skills) if skills.len() == 2));
        let mut app = App::detached();
        app.input.set("/just-".into());
        let entries = app.entries().list.len();
        let mut notifier = notify::Notifier::from_env();
        let mut tab = title::Tab::new(PathBuf::new());
        assert!(apply(&mut app, &mut notifier, event, &mut tab));
        assert_eq!(app.suggestion(), "added");
        assert_eq!(app.entries().list.len(), entries);
        std::fs::remove_dir_all(new).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&event, Event::Skills(skills) if skills.len() == 1));
        apply(&mut app, &mut notifier, event, &mut tab);
        assert!(app.suggestion().is_empty());
        assert_eq!(app.entries().list.len(), entries);
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), watch)
            .await
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn private_startup_waits_for_the_persistence_boundary() {
        let (user, _users) = mpsc::channel(1);
        let (control, mut controls) = mpsc::channel(1);
        let session = Session::new(
            "m".into(),
            "medium".into(),
            "general".into(),
            user,
            control,
            Arc::new(agent::Cancel::default()),
            Arc::new(Policy::default()),
            None,
        );
        let starting = start_private(&session);
        tokio::pin!(starting);
        tokio::select! {
            result = &mut starting => panic!("private startup returned early: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(session.privacy.active());
        assert!(!session.privacy.ready());
        let Some(Control::Private(privacy)) = controls.recv().await else {
            panic!("private startup did not reach the persistence boundary");
        };
        privacy.finish(true);
        session.on_agent(AgentEvent::Private {
            active: true,
            ready: true,
        });
        starting.await.unwrap();
        assert!(session.privacy.ready());

        session.privacy.begin();
        let retry = start_private(&session);
        tokio::pin!(retry);
        tokio::select! {
            result = &mut retry => panic!("private startup returned early: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        let Some(Control::Private(privacy)) = controls.recv().await else {
            panic!("private retry did not reach the persistence boundary");
        };
        privacy.finish(false);
        session.on_agent(AgentEvent::Error("erasure failed".into()));
        assert!(
            retry
                .await
                .unwrap_err()
                .to_string()
                .contains("erasure failed")
        );
        assert!(!session.privacy.ready());
    }

    /// The draw loop applies a whole batch and then draws once, so `apply` says whether
    /// the view changed and the batch takes the union.
    #[test]
    fn a_batch_of_events_is_one_redraw() {
        let mut app = App::detached();
        let mut notifier = notify::Notifier::from_env();
        let mut tab = title::Tab::new(std::path::PathBuf::new());
        let batch = vec![
            Event::Session(session::Event::User("go".to_string())),
            Event::Session(session::Event::Text("hi".to_string())),
            Event::Tick,
            Event::Session(session::Event::TurnEnd),
        ];
        let dirty = batch
            .into_iter()
            .map(|event| apply(&mut app, &mut notifier, event, &mut tab))
            .fold(false, |dirty, next| dirty | next);
        // One draw covers the batch, and every event in it has already been applied.
        assert!(dirty);
        assert!(!app.working);
    }

    #[test]
    fn a_resize_is_drawn_even_when_idle() {
        let mut app = App::detached();
        let mut notifier = notify::Notifier::from_env();
        let mut tab = title::Tab::new(std::path::PathBuf::new());
        app.tick();
        assert!(apply(&mut app, &mut notifier, Event::Resize, &mut tab));
    }

    #[test]
    fn the_tab_follows_the_turn_and_its_approval() {
        let mut app = App::detached();
        let mut notifier = notify::Notifier::from_env();
        let mut tab = title::Tab::new(std::path::PathBuf::from("/home/u/bhai"));
        let mut step = |app: &mut App, event| {
            apply(app, &mut notifier, Event::Session(event), &mut tab);
            tab.refresh(tab_state(app))
        };
        assert_eq!(
            step(&mut app, session::Event::User("go".to_string())).as_deref(),
            Some("bhai · working")
        );
        assert_eq!(
            step(&mut app, session::Event::Titled("fix cache".to_string())).as_deref(),
            Some("fix cache · working")
        );
        let approval = session::Event::Approval {
            id: 1,
            tool: "bash".to_string(),
            command: "rm -rf target".to_string(),
            preview: None,
            offers: Default::default(),
        };
        assert_eq!(
            step(&mut app, approval).as_deref(),
            Some("fix cache · approval?")
        );
        // Text streaming while the approval waits leaves the title alone.
        assert_eq!(step(&mut app, session::Event::Text("hi".to_string())), None);
        let resolved = session::Event::Resolved {
            id: 1,
            accepted: true,
            remember: None,
        };
        assert_eq!(
            step(&mut app, resolved).as_deref(),
            Some("fix cache · working")
        );
        assert_eq!(
            step(&mut app, session::Event::TurnEnd).as_deref(),
            Some("fix cache")
        );
    }

    #[test]
    fn an_approval_and_a_turn_end_are_worth_a_notification() {
        let root = std::path::Path::new("/home/u/bhai");
        let approval = session::Event::Approval {
            id: 1,
            tool: "bash".to_string(),
            command: "rm -rf target".to_string(),
            preview: None,
            offers: Default::default(),
        };
        assert_eq!(
            attention(&approval, root).as_deref(),
            Some("bhai · bhai: bash needs approval")
        );
        assert_eq!(
            attention(&session::Event::TurnEnd, root).as_deref(),
            Some("bhai · bhai: done")
        );
        let fired = session::Event::Scheduled {
            id: "abc123".to_string(),
            origin: schedules::Origin::User,
            spec: "in 20m".to_string(),
            text: "check CI".to_string(),
            missed: false,
            queued: true,
        };
        assert_eq!(
            attention(&fired, root).as_deref(),
            Some("bhai · bhai: `in 20m` fired: check CI")
        );
        assert_eq!(
            attention(&session::Event::Text("hi".to_string()), root),
            None
        );
    }

    fn parse(args: &[&str]) -> Result<(Option<u16>, bool)> {
        parse_args(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
            .map(|a| (a.serve, a.headless))
    }

    fn row(input: u64, cached: u64, expected: Option<u64>) -> CacheRow {
        CacheRow {
            usage: client::Usage {
                input,
                cached,
                ..client::Usage::default()
            },
            hit: cache::Hit {
                expected_cached: expected,
                hit_ratio: expected.map(|e| cached as f64 / e as f64),
            },
        }
    }

    #[test]
    fn cache_check_table_and_verdict() {
        let rows = [
            row(1500, 0, None),
            row(1520, 1408, Some(1408)),
            row(1540, 128, Some(1408)),
        ];
        let table = cache_table(&rows);
        let lines: Vec<_> = table.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].ends_with("  first"), "{table}");
        assert!(lines[2].contains(" 100%  hit"), "{table}");
        assert!(lines[3].contains("  9%  MISS"), "{table}");
        assert!(cache_check_passed(&rows));
        assert!(!cache_check_passed(&[
            row(1500, 0, None),
            row(1520, 0, Some(1408))
        ]));
    }

    #[test]
    fn cache_check_offers_the_tools_past_the_narrowing() {
        let prompt = crate::prompt::SystemPrompt::default();
        let tools = cache_check_tools(tools::Registry::for_prompt(&prompt)).schemas();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for name in ["goal", "update_plan", "update_notes", "update_title"] {
            assert!(names.contains(&name), "{name} missing from {names:?}");
        }
    }

    #[test]
    fn cache_check_pads_a_short_prefix_past_the_minimum() {
        let system = prompt::system_prompt(&[], Vec::new());
        let short = SystemPrompt {
            text: "Be brief.".to_string(),
            ..system
        };
        let input = cache_check_prefix(&short, &[]);
        assert_eq!(input.len(), 1);
        let padded =
            profile::build(&short, &[], &input, &[], &tokens::ByteEstimate).estimated_tokens;
        assert!(padded >= CACHE_CHECK_PREFIX, "{padded}");

        let tools = tools::Registry::for_prompt(&short).schemas();
        let long = SystemPrompt {
            text: FILLER.repeat(200),
            ..short
        };
        assert!(cache_check_prefix(&long, &tools).is_empty());
    }

    fn parsed(args: &[&str]) -> Result<Args> {
        parse_args(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn unattended_input_is_validated_before_starting_the_session() {
        assert_eq!(
            exec_prompt("-".to_string(), "review\n".as_bytes()).unwrap(),
            "review\n"
        );
        assert_eq!(
            exec_prompt("review".to_string(), "ignored".as_bytes()).unwrap(),
            "review"
        );
        assert!(exec_prompt("-".to_string(), " \n".as_bytes()).is_err());
        assert!(exec_prompt("".to_string(), "unused".as_bytes()).is_err());
        let unreadable = std::io::Error::other("cannot read");
        struct Unreadable(std::io::Error);
        impl std::io::Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0.kind(), self.0.to_string()))
            }
        }
        assert!(exec_prompt("-".to_string(), Unreadable(unreadable)).is_err());
    }

    #[test]
    fn exec_flags() {
        let a = parsed(&["exec", "fix it", "--json", "--mode", "auto"]).unwrap();
        assert_eq!(a.exec.as_deref(), Some("fix it"));
        assert!(a.json);
        assert_eq!(parsed(&["exec", "-"]).unwrap().exec.as_deref(), Some("-"));
        assert!(parsed(&["exec"]).is_err());
        assert!(parsed(&["--json"]).is_err());
        assert!(parsed(&["exec", "x", "--serve", "--headless"]).is_err());
        assert!(parsed(&["exec", "x", "--workflow", "w"]).is_err());
        let served = parsed(&["exec", "x", "--serve", "9000", "--token-file", "/t"]).unwrap();
        assert_eq!((served.serve, served.headless), (Some(9000), false));
        assert_eq!(
            served.token_file.as_deref(),
            Some(std::path::Path::new("/t"))
        );
        assert_eq!(parsed(&["--serve", "-p", "x"]).unwrap().serve, Some(7878));
        assert_eq!(parsed(&["exec", "--serve=1", "x"]).unwrap().serve, Some(1));
        for refused in [
            vec!["sessions", "--serve"],
            vec!["usage", "--serve", "1"],
            vec!["identities", "--serve", "--headless"],
            vec!["exec", "x", "--token-file", "/t"],
        ] {
            assert!(parsed(&refused).is_err(), "{refused:?}");
        }
    }

    /// Served, an approval is shown on stderr while it waits, and its answer after.
    #[test]
    fn served_exec_says_an_approval_is_waiting() {
        use session::Event;
        let approval = Event::Approval {
            id: 3,
            tool: "bash".to_string(),
            command: "ls".to_string(),
            preview: None,
            offers: permissions::Offers::default(),
        };
        let resolved = Event::Resolved {
            id: 3,
            accepted: true,
            remember: None,
        };
        let events = [approval, resolved, Event::TurnEnd];
        let (_, out, err, _) = exec_run(&events, false);
        assert_eq!((out.as_str(), err.as_str()), ("\n", ""));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut run = ExecRun {
            served: true,
            ..ExecRun::default()
        };
        for event in &events {
            run.event(event, false, &mut out, &mut err).unwrap();
        }
        let err = String::from_utf8(err).unwrap();
        assert_eq!(
            err,
            "[approval 3] bash: ls (POST /approve or /reject)\n[approval 3] approved\n"
        );
    }

    fn exec_run(events: &[session::Event], json: bool) -> (bool, String, String, bool) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut run = ExecRun::default();
        let mut over = false;
        for event in events {
            over = run.event(event, json, &mut out, &mut err).unwrap();
            if over {
                break;
            }
        }
        (
            run.failed,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            over,
        )
    }

    #[test]
    fn exec_json_is_one_event_per_line_and_ends_at_the_turn() {
        use session::Event;
        let (failed, out, _, over) = exec_run(
            &[
                Event::Text("hi".to_string()),
                Event::TurnEnd,
                Event::Text("never".to_string()),
            ],
            true,
        );
        assert!(!failed && over);
        assert_eq!(
            out,
            "{\"type\":\"text\",\"data\":\"hi\"}\n{\"type\":\"turn_end\"}\n"
        );
    }

    #[test]
    fn exec_text_keeps_stdout_to_the_answer() {
        use session::Event;
        let (failed, out, err, _) = exec_run(
            &[
                Event::ToolStart {
                    tool: "bash".to_string(),
                    summary: "ls".to_string(),
                    preview: None,
                },
                Event::Text("done".to_string()),
                Event::TurnEnd,
            ],
            false,
        );
        assert!(!failed);
        assert_eq!(out, "done\n");
        assert_eq!(err, "$ ls\n");
    }

    #[test]
    fn exec_fails_on_a_failed_or_interrupted_turn_but_not_a_notice() {
        use session::Event;
        let fails = |event| exec_run(&[event, Event::TurnEnd], true).0;
        assert!(fails(Event::TurnFailed("401".to_string())));
        assert!(fails(Event::Interrupted));
        assert!(!fails(Event::Error("usage log: disk full".to_string())));
    }

    #[test]
    fn serve_flags() {
        assert_eq!(parse(&[]).unwrap(), (None, false));
        assert_eq!(parse(&["--serve"]).unwrap(), (Some(7878), false));
        assert_eq!(parse(&["--serve", "9000"]).unwrap(), (Some(9000), false));
        assert_eq!(
            parse(&["--serve", "--headless"]).unwrap(),
            (Some(7878), true)
        );
        assert_eq!(
            parse(&["--serve", "--profile"]).unwrap(),
            (Some(7878), false)
        );
        assert!(parse(&["--headless"]).is_err());
        assert!(parse(&["--serve", "nope"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
    }

    #[test]
    fn instruction_flags() {
        let flags = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            parse_args(&args).unwrap().flags
        };
        assert_eq!(flags(&[]), Flags::default());
        assert!(flags(&["--no-global"]).no_global);
        assert!(flags(&["--no-project"]).no_project);
        let bare = flags(&["--bare", "--profile"]);
        assert!(bare.bare && !bare.no_global);
    }

    #[test]
    fn model_flags() {
        let picked = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            parse_args(&args).map(|a| (a.model, a.effort))
        };
        assert_eq!(picked(&[]).unwrap(), (None, None));
        assert_eq!(
            picked(&["--model", "ollama:gemma4:e2b", "--effort", "low"]).unwrap(),
            (
                Some("ollama:gemma4:e2b".to_string()),
                Some("low".to_string())
            )
        );
        assert!(picked(&["--model"]).is_err());
        assert!(picked(&["--effort"]).is_err());
    }

    #[test]
    fn env_mode_reads_ask_and_auto_and_refuses_bypass() {
        use permissions::Mode;
        assert_eq!(env_mode(None).unwrap(), None);
        assert_eq!(env_mode(Some("  ")).unwrap(), None);
        assert_eq!(env_mode(Some("auto")).unwrap(), Some(Mode::Auto));
        assert_eq!(env_mode(Some("ask")).unwrap(), Some(Mode::Ask));
        assert!(env_mode(Some("bypass")).is_err());
        assert!(env_mode(Some("yolo")).is_err());
    }

    #[test]
    fn the_mode_flag_wins_over_the_env_mode() {
        let mut args = parsed(&["--mode", "bypass"]).unwrap();
        args.flags.mode = args.flags.mode.or(env_mode(Some("auto")).unwrap());
        assert_eq!(args.flags.mode, Some(permissions::Mode::Bypass));
    }

    #[test]
    fn mode_flag() {
        let mode = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            parse_args(&args).map(|a| a.flags.mode)
        };
        assert_eq!(mode(&[]).unwrap(), None);
        assert_eq!(
            mode(&["--mode", "auto"]).unwrap(),
            Some(permissions::Mode::Auto)
        );
        assert!(mode(&["--mode"]).is_err());
        assert!(mode(&["--mode", "yolo"]).is_err());
    }

    #[test]
    fn as_flag() {
        let identity = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            parse_args(&args).map(|a| a.identity)
        };
        assert_eq!(identity(&[]).unwrap(), None);
        assert_eq!(
            identity(&["--as", "router"]).unwrap().as_deref(),
            Some("router")
        );
        assert!(identity(&["--as"]).is_err());
    }

    #[test]
    fn resume_flag() {
        let resume = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            parse_args(&args).map(|a| a.resume)
        };
        assert_eq!(resume(&[]).unwrap(), None);
        assert_eq!(resume(&["--resume"]).unwrap(), Some(None));
        assert_eq!(
            resume(&["--resume", "abc", "--profile"]).unwrap(),
            Some(Some("abc".to_string()))
        );
        assert!(resume(&["--resume", "--as", "router"]).is_err());
    }

    #[test]
    fn pick_flag() {
        let pick = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            parse_args(&args).map(|a| a.pick)
        };
        assert!(!pick(&[]).unwrap());
        assert!(pick(&["--pick", "--profile"]).unwrap());
        assert!(pick(&["--pick", "--serve"]).unwrap());
        for refused in [
            &["--pick", "--resume"][..],
            &["--pick", "--as", "router"],
            &["--pick", "--serve", "--headless"],
            &["--pick", "exec", "hi"],
            &["--pick", "--workflow", "w"],
        ] {
            assert!(pick(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn profile_flag() {
        let args = ["--profile"].map(String::from);
        assert!(parse_args(&args).unwrap().profile);
        assert!(!parse_args(&[]).unwrap().profile);
    }

    #[test]
    fn strict_cache_flag() {
        let args = ["--strict-cache"].map(String::from);
        assert!(parse_args(&args).unwrap().strict_cache);
        assert!(!parse_args(&[]).unwrap().strict_cache);
    }
}
