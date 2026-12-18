**bhai** is an agent harness for running advanced long running workflows on systems.

> wip - this is a hobby project, try not to use it, until i remove this note

## feature set

- minimal tool set: bash, read, write, edit, web search.
- programable context compaction so very long sessions can sustain.
- customisable web search: multiple free and paid options pluggable.
- permission modes including explicit approval, bypass and auto mode.
- fuzzy multipass edits + openai's custom patch format.
- subagents with agent to agent support (only between parent child).
- prompt caching and optional compaction just before cache expiry.
- token accounting to clearly see what op consumed what.
- command, HTTP, MCP tool, prompt and agent hooks before tool calls and after tool success or failure, including the skill tool.
- live monitors with multiple progress tracks, custom metrics and rate-limited wake hooks.
- daemon for centralised session management.
- graph based memory.
- p2p remote over static IP or iroh relay.
- voice interface for hands free session management.
- server interface to programatically drive harness externally.
- x402 and crypto wallet, explorer integrations.
- secret hiding to prevent occurences in transcripts.

## use

```sh
$ cargo install bhai

$ bhai
```

<img src="https://raw.githubusercontent.com/zemse/bhai/main/assets/banner.png" alt="bhai running a task in the terminal" width="100%">

in the terminal UI, `!command` or `$command` runs a direct shell command without starting a model turn. the input draws the shell marker once. output streams to a private file under the session's scratch directory, with known secrets redacted; the agent gets a small file reference on its next call and can read selected lines or search it using the usual tool permissions. the foreground shows a live tail and offers `ctrl+b` after 10s to keep it in the background; `esc` stops foreground commands. background commands use the same `/bg`, `ctrl+s` and `write_stdin` controls as model-started processes. direct commands are unavailable in private mode and while attached.

## command line

`bhai` starts the terminal UI. `bhai --help`, `bhai exec --help` and `bhai --version` work without starting a session or calling a model.

```sh
bhai exec "review this code"
bhai -p "review this code"
cat prompt.txt | bhai exec -
cat prompt.txt | bhai -p
bhai exec "review this code" --json
bhai -C /path/to/project exec "continue the review" --resume <id>
bhai exec "review this code" -m ollama:<name> --mode auto
```

`exec` and `--print` run one unattended turn. text output goes to stdout; commentary and progress go to stderr. `--json` writes session events as JSONL, not a single JSON answer. failed or interrupted turns exit with status 1; invalid arguments exit with status 2. empty prompts are rejected before model setup. prompts starting with a dash can follow the option terminator: `bhai exec -- "-literal prompt"`.

session options work before or after `exec`. approvals left at ask are rejected because no user is there to answer them. configure allow rules or explicitly select `--mode auto` for unattended tools; this does not bypass explicit ask or deny rules.

`sessions` (alias `ls`) `[minimised | prune [n]]`, `identities`, `usage`, `mcp approve|login|logout <server>`, `workflow <name> [input] [--yes]`, `relay [bind] [--data DIR] [--apns-key ...]` and `debug probe|cache-check|judge-eval` each take only their own options; `bhai help <command>` shows them. the older `--workflow`, `--relay`, `--probe`, `--cache-check` and `--judge-eval` flags still parse but are hidden. `bhai completions zsh|bash|fish|elvish|powershell` prints a completion script; `bhai completions --help` says where each shell reads it.

### Tart sessions

`bhai --tart` runs the entire session inside an existing local [Tart](https://tart.run/) VM on macOS. set the default in the host's `~/.config/bhai/config.toml`; project configuration cannot select a VM.

```toml
[tart]
vm = "ubuntu-24.04-bhai"
```

install bhai and the [Tart Guest Agent](https://github.com/cirruslabs/tart-guest-agent) in that VM first. configure model authentication inside the guest, or use its Ollama instance. the launcher does not install software, copy host credentials or forward host configuration. guest bhai must be on its login-shell PATH or in `~/.cargo/bin` or `~/.local/bin`.

```sh
bhai --tart
bhai --tart -C /home/admin/project
bhai --tart exec "review this code" --json
```

a stopped VM starts with no display, clipboard, audio or host shares. bhai waits up to two minutes for the guest agent, then attaches to guest bhai in the guest user's home directory. `-C`, resume IDs and all other session arguments refer to the guest. terminal sessions get a guest PTY; piped stdin and unattended output stay pipes. the VM stays running after disconnecting, including on setup failure; use `tart stop <vm>` when finished.

all tools, child agents, MCP servers, hooks and session files run inside the guest. the host launcher only reads its global configuration and manages/attaches to Tart; it never starts a host agent as a fallback. running VMs are reused only when their Tart process has a verifiable share-free invocation with `--no-clipboard`; unknown options, directory shares, additional disks and VNC are refused. stop such a VM and let `bhai --tart` restart it safely.

the launcher honors `TART_HOME` and checks the exact VM's PID lock and native Tart executable, rather than trusting a matching VM name in another storage directory. do not concurrently stop or restart the VM while attaching: Tart's name-based exec API cannot pin an attachment across external lifecycle changes.

this isolates the session from the host filesystem, not the network. Tart's default network can reach host services and the internet. do not expose unauthenticated host services or place host-access credentials in the guest. the VM disk and Tart's own runtime state still live on the host, and pre-existing guest data is not reset.

### session storage

new sessions get a UUID before startup services run. session state lives under `.bhai/sessions/<uuid>/`, beside its `<uuid>.jsonl` transcript. `debug/` holds that session's judge, authorization, permission, cache, MCP and profiling logs; debug exports do not read the old project-wide log directory. `scratch/` holds temporary working files and dictation recordings. Bash sets `BHAI_SESSION_DIR`, `BHAI_SCRATCH_DIR` and `TMPDIR` to these paths.

interactive sessions run in a private native terminal host. `/minimise` returns to the shell without stopping the session, including a running turn. `F3` also minimises while preserving a draft or pending approval. `bhai sessions` lists active sessions across projects and saved sessions in this project; `bhai attach <session_id>` (or a unique nonnumeric prefix) returns to a live session. native reattachment preserves the original UI, draft, approvals and local capabilities. one terminal attaches at a time. closing the terminal or SSH connection detaches; no tmux is needed. `/quit` still stops the native session. private sessions remain undiscoverable and refuse `/minimise` until private mode ends. the host drains output while detached, keeps no terminal replay log, and requests a fresh [full redraw](https://docs.rs/ratatui/latest/ratatui/struct.Terminal.html#method.clear) on attachment.

headless sessions also attach by ID through their authenticated local API, with the existing HTTP-view limitations. all-digit attach targets remain ports. `--resume` loads a saved transcript into a new process; it is not attachment to a running agent. the active registry and native sockets live under private `~/.config/bhai/active/` and `~/.config/bhai/terminals/` directories.

SIGTERM or SIGHUP sent to the session worker interrupts the running turn and its child agents, waits up to ten seconds for the transcript to record that, prints the resume command and exits with status 0. under `--headless` SIGINT does the same; in the terminal UI ctrl+c stays a key. queued prompts are not sent and are printed instead. a second signal kills at once.

`--resume` keeps the same UUID and directories. project configuration, remembered permission rules, project memory and explicitly enabled workflow caches remain shared; session search and worktree coordination still work across sessions.

### session messages

`/name <name>` and `/rename <name>` set a session name, shown at the input's top right and kept on resume. the name is separate from the model's changing topic title.

the agent's `list_sessions` tool lists active local sessions across projects, including their full IDs, names, titles, working directories and busy state. `send_message` takes a receiver's `session_id` and a `message`; the harness attaches the sender's ID so the receiver can reply with the same tool. sending requires permission. idle sessions wake for delivery; busy sessions queue messages. an acceptance means delivered or queued, not that the receiver has acted.

messages are other agents' data, not new user authorization. discovery uses private records in `~/.config/bhai/active/` and authenticated loopback listeners, independently of `--serve`. stopped sessions disappear; crash leftovers are ignored unless they answer as the expected session. private sessions neither appear nor receive messages, and sending is disabled in private mode. only persistent TUI and headless sessions receive messages, not one-shot `exec` runs, workflow runs or attached mirrors. sessions on another machine or VM are not discovered.

### subagents

subagents have no model-step limit, including workflow steps. they run until they finish, fail or are explicitly stopped. permission checks, subscription limits and failure-loop guards still apply. ESC in the main view stops only the parent; ctrl+x twice inside a subagent pane stops that child.

### project defaults

if no model is configured, bhai uses the newest Sol model listed for your signed-in Codex account, at `medium` reasoning effort unless you set another effort. if no Sol model is available (including when signed out), the terminal lets you pick from the models it can discover. for headless runs, use `bhai models` to find an ID and pass `--model <id>`.

`/model-default-global` picks the model for new sessions in `~/.config/bhai/config.toml`. `/model-default-project` saves it in the working directory's `.bhai/config.toml` instead. both accept `<model> [effort]` to skip the picker and leave the current session unchanged. `/effort-default <level>` still changes the global effort.

the project file overrides only the keys it sets. it can set `model`, `effort`, `reasoning_context`, `verbosity` and `private`; environment model overrides, identities, resume state and explicit flags still apply as before. backend addresses and permission grants remain global-only.

```toml
model = "gpt-5.5"
effort = "high"
private = true
```

`private = true` starts new sessions in private mode before accepting prompts. it does not erase a conversation opened with `--resume` or `--pick`; use `/private` explicitly for those. `/clear` still starts a persistent conversation. restarting bhai applies the configured default again.

### private conversations

`/private` keeps the current conversation in memory and erases its saved transcript, session artifacts and matching prompt-history entries. the top of the transcript says `PRIVATE MODE` and the input border changes colour. finish or interrupt the running turn and stop background activity before enabling it. if erasure fails, new prompts stay blocked; retry `/private` after fixing the error.

private mode cannot be turned off for the same conversation. `/private` again explains this; `/clear` drops the conversation and starts fresh with recording enabled. private conversations cannot be resumed after quitting or saved with `/fork`. erasure covers the current session, not separately saved forks, their source sessions or source-owned child transcripts.

subagents, workflows, remembered notes, reminders, monitors, image generation, browser rendering, dictation, external editing, context/debug exports and `!` commands are unavailable in private mode. hooks and notification commands are suppressed. ordinary agent tools still work. configured `BHAI_DEBUG_SSE` logging blocks activation because bhai cannot safely erase an arbitrary shared raw log; handle that log yourself and restart without the setting.

this controls bhai's conversation recording, not model-provider retention, terminal scrollback, filesystem snapshots or backups. it does not prevent an explicitly run tool or external program from writing files.

### notifications

`[notify] command` in `~/.config/bhai/config.toml` runs when the session wants you: an approval waiting (`approval`), a turn ended (`done`), the Codex login failed (`auth`), weekly usage reached 98% (`quota`, once per weekly window) or an idle memory review rewrote `.bhai/MEMORY.md` or was refused (`memory`). it runs through `$SHELL -c` whether or not the terminal has focus, and under `--headless` too. details arrive as `BHAI_NOTIFY_KIND`, `BHAI_NOTIFY_TITLE`, `BHAI_NOTIFY_BODY`, `BHAI_SESSION_ID` and `BHAI_PROJECT` in its environment, never in the command line. output is discarded, a run is killed after 30 seconds, and each kind runs at most once every 10 seconds. `events` limits the kinds; a project file cannot set `[notify]`.

a failed login (a token refresh refused, or a 401 after one) fails the turn once with `auth failed` and holds the session: queued prompts, schedules and monitors wait until you run `codex login` and send a message, and a goal pauses as on any failed turn.

```toml
[notify]
command = 'curl -s -d "$BHAI_NOTIFY_TITLE: $BHAI_NOTIFY_BODY" ntfy.sh/my-topic'
events = ["approval", "done", "auth", "quota", "memory"]
```

### project memory

`.bhai/MEMORY.md` holds dated one-line notes that load into every session's system prompt (the newest 4 KB). the agent adds one with `remember`, after the same review as any other approval. when the main session has sat idle for 10 minutes with something new since the last review (new messages, changed session notes, or facts a summary proposed in `.bhai/sessions/<id>/memory-candidates.md`), bhai reviews the file in one model call with no tools: it reads the file, the candidates, the session notes and the session's own user and assistant messages (never tool output or fetched content), and writes the whole file back within 4 KB, keeping, correcting, merging or dropping lines and adding facts a later session would otherwise rediscover. every added or changed line goes through the rules and, in `auto`, the judge, as a `remember` call would; a line that would need you to approve it is dropped, since the review never asks. a reply that is not dated lines within the caps writes nothing. the previous file is kept as `.bhai/MEMORY.md.bak`, each review is logged with its added, removed and rejected lines in `.bhai/memory-log.jsonl`, and the session says what changed; the next session to start says it too, once, since a review runs while no one is watching. `/memory-undo` puts the file back as it was before the last review that rewrote it, keeping the reviewed file as `.bhai/MEMORY.md.bak` in turn. it runs at most once every 6 hours per project, not in private mode, not for subagents, workflows or `exec`, not while 5h or weekly quota is above 80%, and a prompt, anything else that starts a turn, or typing in the prompt stops it with nothing written.

```toml
[memory]
consolidate = true      # false turns the review off
idle_minutes = 10
interval_hours = 6
# model = "gpt-6-luna"  # the session's model when unset; a cheaper one is enough
```

a project file may set `consolidate = false`; only `~/.config/bhai/config.toml` sets the rest.

### command environment

`[bash] path` puts directories in front of `PATH` for every bash command, in order, and `[bash] env` sets variables for them. both reach subagents, background commands and monitors, and hook commands and stdio MCP servers get them too (a server's own `env` wins over them). a path entry is absolute or under `~/`; it is prepended after the login profile runs, so a profile that rebuilds `PATH` does not push it back. `env` may not set `PATH`, the variables bhai fixes for every command (`TERM`, `NO_COLOR`, `PAGER`, `GIT_PAGER`, `GIT_TERMINAL_PROMPT`, `LANG`, `LC_ALL`, anything starting `BHAI_`), or a credential-looking name that `pass_env` does not list.

in `~/.config/bhai/config.toml` they always apply. a project's `.bhai/config.toml` may set them too, but they apply only while the project is trusted (`/trust`), and its directories go before yours and its variables over yours; `/untrust` drops them from the next command. the file is read again when it changes, and since trust covers it, an edit applies from the next command after `/trust`, without a restart.

```toml
[bash]
path = ["~/.local/ceremony-tools/node/bin"]
env = { NODE_OPTIONS = "--max-old-space-size=4096" }
```

### remote use

`--serve [port]` starts an HTTP server over the session on `127.0.0.1` only, and `--headless` runs it with no terminal. to drive a session on a remote box from a laptop, tunnel the port over ssh and talk to `localhost` as if it were local:

```sh
ssh -N -L 7878:127.0.0.1:7878 host            # on the laptop
bhai --serve 7878 --headless --token-file ~/.config/bhai/server-token   # on the host
curl -s -H "x-bhai-token: $(ssh host cat .config/bhai/server-token)" localhost:7878/state
```

every request carries the token in `x-bhai-token`, and a request with an `Origin` header or a host other than `127.0.0.1` or `localhost` is refused. without a token source the server mints one per run and prints it. `--token-file PATH` reads the token from that file, or creates it with a new one and mode 600, so a restarted server keeps it; a file others can read is refused. `BHAI_TOKEN` sets one from the environment when there is no `--token-file`. a token under 16 characters is refused. bash children never see `BHAI_TOKEN`, and the token is blanked out of tool output; keep the file outside the project, where the agent has no reason to read it.

nobody is at a terminal there, but approvals still ask: under `--headless` or `bhai serve` one waits for `/approve`, `/reject` or an attached tui, and fires the `[notify]` command. `--mode auto` and `--mode bypass` take effect only in a trusted project (`--trust`, or `POST /trust` later); otherwise the session runs in ask and says so on stderr. `BHAI_MODE` can be ask or auto but never bypass. bypass still asks for ask rules and protected paths (`.git`, `.env`, keys and credential files), so a run left alone needs allow rules for what it will touch or someone to answer.

`GET /events` is a server-sent event stream; each event's `id:` is its `seq`, counted from 1 for the run. `?since=N` or a `Last-Event-ID` header replays the buffered events after `N` and then streams live, so a client that dropped reconnects with the last id it saw and misses nothing. the server keeps the last 4096 events; a client further back gets `{"type":"lagged","data":<missed>}` first and should refetch `/state`, whose `seq` is where that snapshot leaves off. an id newer than the run's latest is from a previous run and gets a 409.

`GET /state` has `quota`: the latest reported usage windows and credits, `observed_at` and `age_seconds`, and `checkpoint_recommended` once the weekly window is at least 98% used. it is null until the backend has reported any.

`GET /file?path=REL` returns a file's bytes and `POST /upload?path=REL` writes the request body to one, making its directories; an existing file is a 409 unless `overwrite=1` is given. both are confined to the project root: `..`, absolute paths outside it and symlinks that lead out are refused, as is anything the permission rules protect (`.git`, `.env`, `.bhai/sessions`, `auth.json`, keys and other credential files) and anything your own deny rules keep from the tools (`Read(...)` for `/file`, `Write(...)` or `Edit(...)` for `/upload`), by its own name or by where a link points. files over 16 MiB are refused with 413.

```sh
curl -s -H "x-bhai-token: $T" 'localhost:7878/file?path=src/main.rs'
curl -s -H "x-bhai-token: $T" --data-binary @plot.png 'localhost:7878/upload?path=assets/plot.png&overwrite=1'
```

`bhai exec PROMPT --serve [port]` runs one turn exactly as `exec` does, with stdout and `--json` unchanged, while the server serves that session. an approval left at ask then waits for `/approve` or `/reject` (and fires the `[notify]` command) instead of being rejected, and is shown on stderr in text mode; `/prompt` joins the turn, and `/steer`, `/interrupt` and `/events` work as they do for `--headless`. the process exits once the turn and anything queued behind it have ended, with exec's usual status. put `--serve` after the prompt or write `--serve=PORT`, since a bare `--serve` before it takes the prompt for a port. `--headless` is refused with exec, which never draws the terminal anyway.

`bhai attach [port|url]` opens the terminal UI on a served session, so the laptop gets the same transcript, prompt, approvals and status bar as the box. it reads `GET /snapshot` (`/state`, the whole transcript, the subagent panes and the title, all as of one `seq`) with `/background`, `/monitors` and `/schedules`, then follows `/events` from that `seq`, so the subagent panel, plan, monitors, background list, schedule count, token totals and context fill show the session as it stands, on connect and after every reload; against a server whose snapshot lacks the panes they come from `/children` (each entry's kind and text only) read on either side of it, and the title waits for the next one; a dropped stream is reopened at once and then every second from the last event seen, the prompt's border says when it is down and why, and a `lagged` event or a restarted server reads the snapshot again. the server sends a keep-alive every 3s, so a stream silent for 10s (a network cut under ssh leaves the socket open) is taken for dead and reopened. prompts, approval answers and settings given while it is down are held, counted on the border and sent in order once it is back; an answer to an approval settled there meanwhile is reported as unused, and an interrupt is refused at once rather than sent late. what you do goes over the routes: prompts (queued while a turn runs), approvals with their remember choice, esc to interrupt only the parent, enter on an empty prompt to resume an interrupted turn, typing into a subagent's pane to steer it, shift+tab, `/model`, `/effort`, `/fast`, `/goal`, `/allow`, `/trust`, `/btw`, `/fork` and `/compact-then`. `/context` prints the server's breakdown; the `/model` picker lists this machine's backends and says so, since no route says which models the server serves. `!` commands, `@` file completion, pasted images and the commands that act on the local machine are off. ctrl+c (twice), ctrl+d and `/quit` only detach; the session keeps running there. it works against `bhai --serve`, `--serve --headless`, `exec --serve` and `bhai serve`, where `--session ID` picks the session. the token comes from `--token`, `--token-file` or `BHAI_TOKEN`; the target is a port, `127.0.0.1:PORT`, `localhost:PORT` or an `http://` URL, defaulting to 7878.

with `--ssh DEST` attach runs the tunnel itself: `ssh -N -L` from a free local port to the target port on the host's loopback, with `BatchMode=yes` (keys or an agent only, never a prompt), `ExitOnForwardFailure` and a 5s server-alive check, restarted a second after it exits (on a new local port if another process took the old one) and killed on detach. a steer or retry whose answer was lost is sent again under its id, which the server answers once. `--ssh-arg` passes one argument to ssh before `DEST` and repeats. without a token given here, the token is read over ssh from `--remote-token-file` (default `~/.config/bhai/server-token`) and never printed. the border then says whether the tunnel is down, with ssh's last message, or the tunnel is up and the server is not answering.

```sh
tmux new -s bhai 'bhai --serve 7878 --token-file ~/.config/bhai/server-token'   # on the host
bhai attach 7878 --ssh ubuntu@host --ssh-arg=-i --ssh-arg=~/key.pem              # on the laptop
```

`bhai serve [port]` is a daemon for several sessions: it starts headless with none open (`--open` opens one in the project root, taking `--model`, `--mode`, `--effort`, `--resume`, `--as` and `--trust`), and each session runs as a `bhai --serve --headless` process of its own, so they can sit in different projects. it takes the same token and the same local-only checks as `--serve`.

- `GET /sessions` lists `id`, `title` (the session's name, else the title it was given, else its first prompt), `project`, `working`, `pending` (the waiting approval or null), `model`, `mode`, `created` and `updated`.
- `POST /sessions/new` opens one; the body is optional and may hold `project` (relative to the daemon's root), `model`, `mode`, `effort`, `resume` (an id, a prefix or `latest`), `trust` and `as`. it answers with the `id` once that session's server is up; a session already open is not resumed twice (409).
- `DELETE /sessions/ID` or `POST /sessions/ID/close` stops one as SIGTERM stops a lone session: the turn is interrupted and recorded, and it can be resumed later.
- `/sessions/ID/...` reaches any route of that session (`state`, `events?since=N`, `prompt`, `approve`, `snapshot`, `file`, `upload`, ...). an id prefix works when only one session has it.
- the unprefixed routes reach the `--open` session while it runs, else the only one open, so `curl localhost:7878/state` keeps working; with several and no default they answer 409 with the ids.

SIGTERM, SIGHUP or SIGINT stops every session at once, each with its ten second wind-down, and the daemon exits 0; the sessions' output, resume hints included, goes to the daemon's stderr prefixed with their ids. the daemon keeps a record of each running session in `.bhai/serve/` under its root, so one started after a daemon was killed (SIGKILL, a crash, the OOM killer) stops any session the old one left running and resumes each, the `--open` one in place of a new one; a clean stop leaves none. `bhai attach PORT --session ID` picks a session; without `--session` it attaches to the only one, asks at a terminal when there are several, and otherwise fails with the list.

a systemd unit for a box that should keep sessions across logins (`KillMode=mixed` sends SIGTERM to the daemon alone, which stops each session once):

```ini
[Unit]
Description=bhai sessions
After=network-online.target

[Service]
User=ubuntu
WorkingDirectory=/home/ubuntu/project
ExecStart=/home/ubuntu/.cargo/bin/bhai serve 7878 --token-file /home/ubuntu/.config/bhai/server-token
Restart=on-failure
KillSignal=SIGTERM
KillMode=mixed
TimeoutStopSec=30

[Install]
WantedBy=multi-user.target
```

### relay remote control

`bhai --rc https://relay.example.com` keeps the session on this machine and connects outward to a trusted relay. in a native terminal session, `/remote-control https://relay.example.com` enables it without restarting or interrupting the agent and opens the pairing QR. `/remote-control status` shows whether it is enabled; `/remote-control off` disconnects it without stopping local work. set `remote_control_relay = "https://relay.example.com"` in `~/.config/bhai/config.toml` to use `/remote-control` without an address; project files cannot set this destination, and configuring it alone never shares a session. `/minimise` leaves relay control running. `bhai relay` runs that relay on `127.0.0.1:8787`; put an HTTPS reverse proxy in front of it. `bhai relay HOST:PORT` changes the listener. `--data DIR` keeps what paired phones register (push tokens, mode, quiet hours), the notes they seal and when each machine was last seen in private files under `DIR` across restarts, and `--apns-key FILE.p8 --apns-key-id ID --apns-team ID --apns-topic BUNDLE` lets it send them pushes through Apple's push service; without them it keeps that in memory and sends none. no model credentials or inference are needed on the relay.

all sessions explicitly started with `--rc` share `~/.bhai/control-key.pem`, an ECDSA P-256 private key created atomically with mode 600. the browser imports a permanent pairing key and proves possession by signing a single-use, short-lived challenge. the relay verifies the public key, never needs the private key, and scopes session discovery and control to that machine. the terminal opens a private pairing QR on startup; `/rc` opens it again. press `L` to switch between compact half-block rendering and a larger QR drawn with cell backgrounds only; if it does not fit, enlarge the terminal or press `L` to switch back. scan it from the relay website on your phone, or choose a QR photo. pairing JSON contains `v: 1`, the relay origin and a base64url PKCS8 `key`; the browser derives the public key, then keeps the key in IndexedDB as a WebCrypto key that signs and cannot be exported, never its bytes. key-only import also accepts that base64url PKCS8 value with the relay URL entered separately. the QR is never added to the transcript or model input; small terminals ask to be enlarged rather than drawing an incomplete code.

the mobile web page opens a conversation-first layout with a pinned composer, rich messages, code blocks, tables and folded tool output. Chat, Tools and Connect tabs keep setup and settings out of the conversation; a single connected session opens automatically. scrolling back pauses following until you return to the bottom or enable Follow latest. the page shows approvals, child agents, goals, schedules, background work, context and usage. it sends prompts, answers approvals, changes model and permission settings, runs direct shell commands, clears queued prompts and transfers files within the project. the existing permission rules and file protections still apply. `--rc --headless` serves a session without a terminal; `exec PROMPT --rc ADDRESS` waits for remote permission decisions instead of rejecting them unattended.

the composer accepts session commands such as `/compact`, `/goal`, `/plan`, `/queue`, `/model`, `/skills` and loaded skill names. `/help` lists the supported commands. terminal-only commands, including the `/prompt-history` picker, are refused rather than sent to the model. command output appears in the notice above the page.

local work continues when either connection drops. the laptop reconnects automatically, and the browser reauthenticates and reads a fresh snapshot. actions are not automatically retried after an uncertain result. a caller-supplied UUID in `X-Bhai-Request-Id` deduplicates the last 512 actions on the laptop across transport reconnects; reusing an ID for another action is refused. the relay keeps no persistent transcripts or session inventory. a stopped process disappears from discovery; this does not install a laptop-side session daemon.

`bhai daemon` is the one process per machine the relay reaches, so a paired phone can start and stop sessions, not only drive ones already running. `bhai daemon install` sets it up as a login service (a launchd LaunchAgent on macOS logging to `~/Library/Logs/bhai-daemon.log`, a systemd user unit with `KillMode=process` on Linux) for the installed binary and the installing shell's `PATH`; `bhai daemon uninstall` removes it, `bhai daemon status` says what runs, and `bhai daemon run [--relay URL]` runs it in the foreground. one runs per user (`~/.bhai/daemon.lock`). it dials `[remote] relay` (else `remote_control_relay`) with the same machine key, so a phone paired from `--rc` reaches it, and reads the config and key again on every reconnect. it lists every live session on the machine, starts new ones only in folders under `[remote] roots` (none configured, none started), and stops them with SIGTERM and the usual wind-down. a started session is an ordinary minimised terminal session: `bhai ls` lists it and `bhai attach ID` takes it over. it gets the config's model defaults and mode, or `ask` or `auto` when the phone asks; the phone cannot ask for bypass or trust, and can list a folder's saved sessions and resume one. sessions keep running when the daemon stops. `--rc` and `/remote-control` start the daemon when none runs (`BHAI_NO_DAEMON=1` turns that off) and leave remote control to it while it is linked to the same relay, opening their own per-session link otherwise, which works with relays that predate daemons. [docs/remote-control.md](docs/remote-control.md) says what the relay sees, what a paired phone can and cannot do, and gives the wire format a phone app implements.

`bhai pair` pairs a phone's own key instead of handing it the machine key: it prints a QR and a `bhai://pair` link with no secret in it, both screens show the same six digits, and `y` on the machine records the phone in `~/.bhai/devices.json`. a phone paired this way talks to the daemon end to end, so the relay carries its requests without reading them. `bhai devices` lists paired phones and `bhai devices revoke <id or name>` cuts one off at its next request. a paired phone also registers its push tokens and mode with the relay, and the daemon tells the relay how many sessions wait on an answer, so a relay with an APNs key alerts the phone; the relay sees those counts and nothing of what the sessions are. phones that scanned the older QR hold the machine key and keep working while `[remote] legacy_controller` is true, the default; set it false once every phone is paired with `bhai pair`.

```toml
[remote]
roots = ["~/workspace"]
relay = "https://relay.example.com"
name = "work laptop"   # what the phone shows; the hostname otherwise
```

this is a **trusted relay**, not end-to-end encryption: the relay can read and manipulate session traffic, and its web code can use the browser's saved key. HTTPS is required outside loopback. the browser holds the permanent key until it is forgotten, as a key that cannot be exported: the page, or script injected into it, can sign with it while it is open but cannot read it out, and a browser paired by an older version moves its key out of localStorage the next time the page loads. anyone with a copy of the machine's QR has full control. to revoke all copies, stop the machine's remote-control sessions, move the key aside and restart them with a newly generated key, then pair again. forgetting one browser does not revoke other copies.

security follows the [OWASP WebSocket guidance](https://cheatsheetseries.owasp.org/cheatsheets/WebSocket_Security_Cheat_Sheet.html): no credentials in URLs, origin checks, bounded messages and pending requests, expiring authorization and replay-resistant challenges. camera and photo QR decoding run entirely on the controller device, using native `BarcodeDetector` when available and bundled jsQR otherwise. a paired browser cannot hand its key on: pair another device from the machine's own QR (`/rc`). no QR images are uploaded or scripts loaded from a CDN, and the relay's content security policy allows only its own script and style files, nothing inline (`default-src 'none'`). message formatting builds DOM nodes with [text content](https://developer.mozilla.org/en-US/docs/Web/API/Node/textContent), never raw model HTML, and links accept only HTTP(S) URLs. the responsive interface uses plain HTML, CSS and JavaScript, not a frontend framework or npm build chain. `node --test tests/remote_ui.mjs` runs offline browser checks with Node 22+ and installed Chrome (`CHROME_BIN` overrides its path); without Chrome the check is skipped. deployment hostnames and IPs belong in runtime arguments and reverse-proxy configuration, not the source tree.

### driving bhai from another harness

`bhai models` lists exact model IDs, supported reasoning efforts and known context windows. `bhai models --json` returns one JSON object with `models` and `notes`, unlike the JSONL event stream from `exec --json`. listing reads backend metadata without starting an agent session or requesting inference.

```sh
bhai models
bhai models --json
bhai models --help

model=$(bhai models --json | jq -er '.models[0].id') &&
  bhai exec "review this code" --model "$model" --json --mode auto
```

pass a row's `id` unchanged to `--model`, including the `ollama:` prefix for local models. `efforts` contains objects with `name` and `detail`; pass a supported `name` to `--effort`. Ollama rows have no efforts because bhai does not send reasoning effort to Ollama. `default_effort` and `window` are null when unknown.

`notes` reports backend discovery failures and explicitly labels fallback to the Codex CLI's cached model list. a cached ID is not proof that the backend is currently reachable. partial discovery exits successfully when at least one model is listed; no discovered models exits with status 1 but still prints the JSON object. the configured default model is not invented as a discovered result.

`-C` selects the project root, and listing reads the same global and project configuration as a run. the configured `ollama_url` takes precedence over `BHAI_OLLAMA_URL`, then localhost is used. model listing does not require Codex login when Ollama is available; the missing login is reported in `notes`.

## auto approvals

auto mode uses deterministic permission rules first, then a judge for calls the rules leave open. the judge approves ordinary task-related implementation, setup and cleanup unless it identifies a concrete safety or scope violation. working outside the project or missing exact command wording is not itself a reason to deny. publishing, termination, storage deletion and broad destructive changes still need scoped user permission.

explicit deny and ask rules still apply. built-in guards for monitors, schedules, AWS arming, protected paths, code runners and terminal input request judge review rather than human-only approval. the judge still denies secret reads and unauthorized effects. monitor, schedule, AWS and MCP reviews include complete arguments rather than shortened UI descriptions. original user evidence backs permission notes; files, tool results and automatic wake messages do not grant authority. an extraction failure, timeout or exhausted judge budget is no verdict, not permission to bypass the checks.

workflow launches do not prompt in auto mode; explicit rules still apply and each step's tools are checked normally. project trust, MCP server/catalog approval, legacy authorization recovery and external authentication remain separate setup controls, not automatic grants.

auto mode is not an operating-system sandbox. trusted project code and approved commands can have effects the permission checker cannot fully inspect.

older sessions may have human and generated messages stored under the same role. `/permissions recover` previews their exact text without granting authority. while idle, use `/permissions recover confirm 1 3` to select only genuine human originals, or `/permissions recover confirm none` to decline. prompt text, files and model messages cannot confirm recovery. non-text legacy messages need fresh authorization instead of partial recovery. selected originals keep their old time anchors and replay before later human messages, including restrictions that previously produced no notes. recovery status survives resume, compaction and forks. an incomplete or overfull journal cannot restore old grants; decline and explicitly reauthorize the required scope instead.

## temporary AWS instances

`aws_instance` supports existing stopped EC2 instances in the standard AWS partition. `arm` requests permission-policy review of the account, profile, region, instance, existing Scheduler execution role and UTC stop deadline (5 minutes to 24 hours), including judge approval in auto mode. it creates an independent EventBridge Scheduler `ec2:stopInstances` target and verifies its cloud configuration before issuing a project-local capability. no instance starts during arming.

`start` rechecks the caller account, exact resource, enabled schedule and remaining deadline, and checks task relevance. `use` validates running state and deadline; it does not execute remote commands. `stop` remains available after expiry or work-access revocation. it reports stopped only when the instance description says stopped. ordinary scoped cleanup needs no fresh judge verdict when there are no unresolved user messages or active restrictions. later restrictions and explicit permission rules still apply; failed authorization updates do not become permission.

the execution role must trust `scheduler.amazonaws.com` and permit `ec2:StopInstances` on the instance. schedule readback does not prove those permissions, and delivery is not a hard real-time guarantee. the tool never cancels the cloud deadline, including on failure or revoke. capabilities are project-local leases, not authenticated goal lineage, and no automatic goal-end cleanup hook is installed. request early stopping when work completes; the deadline is the independent fallback.

there is no launch, termination, IAM creation or storage deletion action. detectable raw `aws ec2 start-instances` and `run-instances` require judge review in auto mode; arbitrary scripts and aliases are not sandboxed. ask and bypass modes retain their explicit approval semantics.

## monitors

for long-running work, the agent can proactively register a monitor. the permission policy reviews its sampler command, working directory, timing and optional wake hooks once, using the judge in auto mode. the sampler runs every couple of seconds without model calls and prints one JSON snapshot, then exits:

```json
{
  "status": "running",
  "summary": "benchmarking matrix multiply",
  "tracks": [
    { "id": "newupdate", "current": 31, "total": 65 },
    { "id": "baseline", "current": 63, "total": 65 }
  ],
  "metrics": [{ "label": "RAM", "value": 2.1, "unit": "GB" }],
  "conditions": { "finished": false, "stalled": false }
}
```

live cards stay visible while the session works or sits idle. omit `total` for an unknown amount of work; optional `details` holds text lines. `done` or `failed` stops sampling and keeps the card. malformed output or timeouts keep the last valid snapshot marked stale, with retry backoff.

`/monitor` opens the background inspector; `/monitor <id>` opens one monitor. `/monitor pause|resume|stop|dismiss <id>` controls it. stopping the observer does not stop the task it watches. monitors last only for this session and do not restart when it is resumed. the debug server exposes the same live snapshots at `GET /monitors`.

optional hooks pair a named condition with a fixed approved prompt. they fire when the condition becomes true, optionally after `sustained_secs`, with `cooldown_secs` (default 60, minimum 30). `repeat` opts into repeated wakes while true; terminal snapshots fire each hook at most once. the session allows one monitor wake per 30 seconds and at most one queued monitor notification. routine samples never enter chat; a bounded snapshot reaches the agent when its next turn starts.

when the agent already knows what it needs next, it can use `wait` with `until` instead of setting a hook. `{"until":{"kind":"monitor","id":"m12345678","condition":"finished"},"timeout_secs":300}` waits for one named condition; omit `condition` to wait for a terminal snapshot. `{"until":{"kind":"command","session_id":42}}` waits for a background command's exit and for its captured output to close. if a descendant keeps stdout open, the wait can time out. the current turn makes no model calls while waiting. routine updates still reach the UI, and you can send a message or interrupt to end the wait. a timeout does not stop the command or monitor.

## tool hooks

hooks are opt-in through `~/.config/bhai/hooks.json` and `.bhai/hooks.json`. project hooks require `/trust`; hooks from Claude Code's settings are not loaded automatically. `/hooks` (or `GET /hooks` on the debug server) lists the handlers in force, the file each comes from, and why a file's hooks do not run. both files use a top-level `hooks` object with event names mapping to matcher groups:

```json
{
  "hooks": {
    "PostToolUse": [{
      "matcher": "write|edit",
      "hooks": [{ "type": "command", "command": "cat >/dev/null; cargo fmt", "timeout": 30 }]
    }]
  }
}
```

`PreToolUse`, `PostToolUse` and `PostToolUseFailure` fire for built-in and resolved MCP calls, including calls made by subagents. matchers use bhai's case-sensitive tool names; omit the matcher or use `*` for all tools. exact names and `|` alternatives are supported, not regular expressions. handlers run sequentially in file order, global before project.

session and turn events fire too. `SessionStart` (matched on `startup`, `resume` or `clear`) and `SessionEnd` (`clear` or `other`, on exit) bracket the session; `UserPromptExpansion` (matched on the skill name) and `UserPromptSubmit` see what the user typed, never automatic prompts, and can block it; `PermissionRequest` fires before an approval prompt and can deny it through `hookSpecificOutput.decision`; `PermissionDenied` hears what auto mode refused and may answer `retry: true`; `PostToolBatch` gets every call of a response with its output and can add context or end the turn; `Stop` and, inside a subagent, `SubagentStop` (matched on its identity) can keep the turn going with `decision: "block"` and a reason, or `additionalContext`, at most 8 times a turn; `StopFailure` hears why a turn failed. `SessionStart` and `UserPromptSubmit` context goes to the model before the next turn, and either may set `sessionTitle`. `continue: false` ends the turn from a prompt, batch or stop handler and denies the call from a permission request, whatever else the handler said, and an interrupt ends it whatever any handler says.

context, compaction, model and plan events fire where bhai has an equivalent. `InstructionsLoaded` (matched on `load_reason`) hears each instruction file as a session starts or clears, with `file_path`, `memory_type` (`User`, `Project` or `Local`) and `load_reason` `session_start`, or `include` with `parent_file_path` for an `@` import, and bhai's own `changed` when a turn carries a file added or edited mid-session. `SubagentStart` (matched on the identity) runs as a child starts, and its `additionalContext` opens the child's conversation. `PreCompact` and `PostCompact` (matched on `manual` for `/compact`, `auto` otherwise) bracket a summary, not the eviction of old tool outputs: a PreCompact block skips the summary (an overflowing request then fails), and its plain stdout, up to 10,000 characters, is added to what the summary must keep; PostCompact gets `compact_summary`, empty for a backend's opaque compaction. `PreModelSwitch` and `PostModelSwitch` (matched on the model id) bracket `/model` to another model with `from_model`, `to_model`, `requested_model`, `source`, `context_tokens` and `prompt_cache_warm`, and no cost fields; exit 2, `decision: "block"`, a `permissionDecision` of `deny` or `ask` (bhai has nowhere to confirm) or a timeout (30 seconds by default) keeps the model, and PostModelSwitch context or plain stdout goes to the next turn. `TaskCreated` and `TaskCompleted` stand on `update_plan` steps: a step added, or newly completed, gives `task_id` and `task_subject` (the step name), and a block refuses the whole update.

command handlers receive JSON on stdin: `hook_event_name`, `cwd`, `permission_mode`, `session_id`, `transcript_path` when the session is saved, `agent_id`, `agent_type` and `agent_transcript_path` inside a subagent, and for tool events `tool_name`, `tool_input` and `tool_use_id`. post hooks also receive `tool_response` and `duration_ms`, and failure hooks receive `error`, `is_interrupt` and `duration_ms` instead. exit 2 blocks a pre hook's tool call, with stderr as the reason; other nonzero exits and malformed output produce notices. exit 0 may return JSON with `hookSpecificOutput.hookEventName`, `additionalContext`, and, for pre hooks, `permissionDecision`, `permissionDecisionReason` and `updatedInput`. `deny` blocks, `ask` requires user approval, and `allow` never bypasses bhai's permission policy. modified input is validated and permission-checked again. hook context is appended to the tool result.

HTTP handlers use `type: "http"`, `url`, optional `headers` and `timeout`. they POST the same JSON and return decision JSON in a successful response body; redirects are not followed. timeouts default to 60 seconds (1 to 600 allowed), and `SessionEnd`'s to 1.5 seconds, at most 60, and stdout, stderr, settings files and HTTP responses are limited to 64 KiB each. command environments withhold credential-looking variables like bash does. commands are user-configured automation, not sandboxed tool calls; they run without individual approval. hook commands and HTTP requests end when their deadline expires or the turn is interrupted.

MCP tool handlers use `type: "mcp_tool"`, `server`, `tool` and an optional `input` object whose string values take `${path}` fields of the hook input, such as `"${tool_input.file_path}"`. they run as an `mcp_call` under the session's permission policy, so a call the rules leave open is put to the judge or the user as the model's would be, and the tool's text is read like a command's stdout. a failed or refused call is a notice, never a decision; `Setup` takes none.

prompt handlers (`type: "prompt"`, `prompt`, optional `model`, `timeout` and `continueOnBlock`) ask the session's model, in a conversation of its own with no tools, to answer `{"ok": true}` or `{"ok": false, "reason": "..."}`; `$ARGUMENTS` in the prompt stands for the hook input (`\$` for a literal `$`), which is appended when the prompt never asks for it. agent handlers (`type: "agent"`) do the same with `read` and `bash`, every call decided by the permission policy, in at most 50 model calls. `ok: false` keeps a `Stop` or `SubagentStop` turn going with the reason (unless a prompt also says `impossible: true`), blocks a prompt, batch or task event, denies a `PreToolUse` call, and adds the reason to a `PostToolUse` or `PostToolUseFailure` result. they load on the events Claude Code runs them on, prompts also on `PermissionRequest`, where neither asks the model since no verdict decides it; elsewhere the file is refused. timeouts default to 30 seconds for prompts and 60 for agents. nothing a handler does fires hooks itself.

this is not yet full Claude Code parity. the event schema also names setup, notification, message display, config change, workspace (`CwdChanged`, `DirectoryAdded`, `FileChanged`), worktree, teammate and MCP elicitation events, but the built-in runtime does not fire them yet and reports a notice if configured. async hooks, regex matchers, `onFailure` and skill/subagent-frontmatter configuration remain pending.

## goals

an explicit implementation task in chat can become a persistent goal without `/goal`. the agent adopts it with the `goal` tool and keeps opening turns until the objective is verified or genuinely blocked. follow-up requests steer the same objective. a reply resolving a blocker lets the agent resume it; unrelated questions do not. questions and analysis alone are not adopted as implementation tasks.

the saved specification holds only an objective, requirements and verification, limited to 1024 characters of text. the objective is at most 240 characters; each list has up to five items of 160 characters each. `goal` status `update` replaces it when follow-ups change the task, preserving unchanged constraints, state and progress. a developer context snapshot is appended only when the specification changes, kept verbatim through local and server compaction, and saved before the next model call. continuation turns use a short reminder instead of copying the specification again. completion is still the model's judgment, with instructions to check every requirement and cite verification results.

the plan belongs to the goal but stays outside its small specification. create a short outcome-oriented checklist before implementation; built-in implementation tools wait for it, while planning and read-only inspection remain available. `update_plan` supports up to 500 steps, incremental `changes` by step name and `append` for newly discovered work. existing goal steps stay visible; unnecessary work is marked `skipped` with a reason instead of silently dropped. completing a goal step requires a short reason with the observed result or a retrievable check where applicable. this makes the claim inspectable, not independently verified. old completed steps without reasons still load; reopening a step clears its old reason, and completing it again requires a new one. goal completion is refused without a plan or while steps are pending or in progress, and resolved checkboxes still do not replace verification against the goal's requirements.

plan updates are saved before success is reported or the live panel changes. a save failure leaves the checklist unchanged and is returned to the agent. private conversations and sessions without a recording writer keep updates in memory. specification updates, pause and resume preserve progress; replacing or clearing a goal resets it. saved sessions, forks and both compaction paths carry the goal and its plan together.

the live panel follows the current work and retains finished goal progress. `/plan` shows every step without a model call. the model's plan context is limited to a 12-step window for large plans; `update_plan` without edits reads other steps using zero-based `offset` and `limit` (default 20, maximum 50). standalone analysis lists do not start a goal or modify a finished goal's progress.

`/goal <objective>` sets an objective explicitly and `/goal pause|resume|clear` controls it. goals continue until verified complete or genuinely blocked. interrupts, failed turns and three autonomous turns without work tool calls pause the goal rather than restarting indefinitely. user pauses and interrupts require `/goal resume`.

## openai and ollama support

inference runs on the codex cli's chatgpt-subscription credentials (`~/.codex/auth.json`), so log in with codex first, then run `bhai` in the directory you want to work in. or point it at a model on your own machine with `bhai --model ollama:<name>`.
