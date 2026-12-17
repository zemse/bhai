# remote control

how a phone reaches bhai sessions on a laptop, what each part can see and do today, and what is planned. the setup itself is in the README under "relay remote control".

## the parts

- **the machine key**, `~/.bhai/control-key.pem`: one ECDSA P-256 key per user per machine, mode 600. the relay knows a machine only by this key's public half; whoever holds the private half is that machine to the relay, and so is any phone it was paired to.
- **the relay**, `bhai relay`, behind an HTTPS proxy: the meeting point. machines dial out to it over WebSocket, phones call its `/api` routes, and it carries requests between them. it never needs model credentials or the private key.
- **the machine daemon**, `bhai daemon`: one per user, started at login or by the first `--rc`. it holds one link to the relay, lists every live session on the machine, starts new ones in allowed folders, stops them, and forwards each session's control routes.
- **a session's own link**: a `--rc` session links to the relay itself only when no daemon carries it there, for relays and machines without a daemon. a session on the same relay as a linked daemon leaves it to the daemon.

## logging in

the relay hands out a single-use nonce (`GET /api/challenge`, 60s), and the caller signs `bhai-rc-v1`, its role and the nonce with the key (`POST /api/auth`). the relay checks the signature as ECDSA P-256 with SHA-256 only and grants a token for that role, scoped to the key's machine: `laptop` for the machine's links, `controller` for a phone. a laptop token is spent by the link it opens. grants expire, and are capped per address and per machine, as are challenges, links and requests in flight.

## what the relay sees today

everything. TLS ends at the relay's proxy, and the relay reads every request and reply in the clear: prompts, transcripts, tool output, files moved with `/file` and `/upload`, session titles, project paths, the machine's hostname and name, and the folders under `[remote] roots`. it keeps none of it on disk and holds no session inventory beyond the live links, but a relay operator, or anyone who takes over the relay, can read all of it as it passes and can send requests of their own down a machine's link as if a phone had. it also serves the web page that holds the phone's copy of the key, so a changed relay can take that key.

so today the relay must be one you trust as much as the machine. run your own.

## what a key holder can do

a phone grant is full control of the machine's remote-control surface:

- list every live session, read its state, snapshot and transcript index, and follow it;
- send prompts and steers, answer approvals, interrupt, retry, set goals and schedules, change model and effort, switch between `ask` and `auto`, run a shell command in the project, read files in the project and write ordinary ones;
- start a session in a folder under `[remote] roots`, optionally resuming a saved one of that folder and in `ask` or `auto`, and stop any session.

and what it cannot, whoever holds the key, enforced on the machine rather than the relay:

- start anything outside `[remote] roots`, or anywhere with no roots configured;
- switch a session to `bypass`, `/trust` a project or add `/allow` rules, by route or as a typed command (403). each of these makes later tool calls run without anyone being asked;
- upload a file that tools run or read as commands on their own: build and package files (`Makefile`, `build.rs`, `Cargo.toml`, `package.json`, `pyproject.toml` and the like), `.envrc` and `.env`, git and CI config, editor task config, and the agent's own instructions and config (`AGENTS.md`, `CLAUDE.md`, `.bhai`, `.claude`);
- get past the permission rules and protected paths, which apply to remote work as they do to the terminal.

the machine marks every request it carries from the relay (`x-bhai-remote`), and the session checks that mark; a terminal or a local client never sends it. a shell command from the phone is still a shell command: these limits stop remote control from silently widening what runs without approval, they do not sandbox a key holder.

to cut off every copy of a key, stop the machine's remote sessions and its daemon, move `~/.bhai/control-key.pem` aside, start again so a new key is made, and pair again. a rotated key takes effect on each link's next reconnect. forgetting the key in one browser does not revoke the others.

## the daemon

`bhai daemon run` takes `~/.bhai/daemon.lock`, listens on loopback behind a token written with its port to `~/.bhai/daemon.json` (mode 600), and records there which relay its link is up to, which is how a `--rc` session knows to leave remote control to it. it reads the config and the key again on every reconnect, backs off up to a minute when the relay is away, and when another daemon with the same key takes the link it logs that loudly and waits 30s, doubling to 15 minutes, before taking it back. sessions it starts run on a terminal host with nothing attached, as `/minimise` leaves one, get the `PATH` the user's shell sets up, and keep running when the daemon stops; `bhai attach ID` takes one over.

## folder roots

```toml
[remote]
roots = ["~/workspace"]
```

only the global config sets them; a project's `[remote]` is ignored. a requested folder is resolved with `~` and a trailing slash allowed, and refused for `..`, a path outside every root, a symlink that leads out, or something that is not a directory. saved sessions are listed and resumed only for folders that pass the same check.

## planned: end-to-end

the relay is meant to become a blind forwarder that a phone and a machine need not trust. not built yet:

- **device keys.** each phone makes its own key and is paired to a machine by an explicit approval on that machine, instead of sharing the machine key. the machine keeps the list of devices, so one can be revoked alone.
- **signed requests.** every request carries the device's signature over its method, route, body, request id and a counter or timestamp; the machine verifies it and refuses replays, so a relay cannot forge or replay an action, only drop it.
- **encryption.** phone and machine agree on session keys through the relay and encrypt bodies end to end; the relay sees which machine and roughly how much, not what.
- **a page the relay cannot change.** the phone side moves into an app (or a pinned page), so a changed relay cannot take the key from the browser.

until those land, the limits above are what stand between a key holder and the machine, and the relay operator counts as one.
