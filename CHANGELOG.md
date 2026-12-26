# Changelog

What has landed, newest first. Add an entry when you land something: one line per change,
grouped under the day. The commit message carries the reasoning and the verification; this
carries the shape of what is there.

## 2026-12-26

- Direct shell input previews matching file and directory paths in grey and fills them in with Tab.

## 2026-12-23

- The subagents pane shows each agent's context usage as a percentage after its first model response.
- Repeated skill loads reuse unchanged instructions already in context instead of adding another full copy.
- `/exit` no longer waits for a busy worktree registry. It leaves cleanup for later and tells you why.

## 2026-12-22

- Bhai lets you edit a draft while a terminal session starts, carries it into the ready prompt, and no longer waits for the terminal's background reply.
- Bhai lists API-supported Codex models even when Codex marks them hidden in its picker, including `gpt-5.6-sol`.
- Bhai draws its startup view before querying the terminal or loading the session. It enables enhanced keyboard input without waiting for a terminal reply.

## 2026-12-20

- Idle native terminals on macOS wait for input instead of spinning at one full core.

## 2026-12-19

- Native sessions record when terminals attach and detach, with the reason the host observed. `/export-debug` shows the timeline under “terminal lifecycle”. The log contains no terminal input or output and is not saved in private mode.

## 2026-12-18

- The relay's browser page is kept as the legacy path's client and hardened. It keeps the pairing in IndexedDB (`bhai-remote`) with the machine key as a non-extractable WebCrypto key instead of its PKCS8 bytes in localStorage, and moves a key an older page saved there on the next load. Export key (the QR and the copyable pairing data) is gone, and with it the bundled qrcode-generator and its two `/static` routes. The script and style moved out of `assets/remote.html` into `assets/remote.js` and `assets/remote.css` (`/static/remote.js`, `/static/remote.css`), and the policy is `default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`, with no `unsafe-inline`. `tests/remote_ui.mjs` now loads the page over HTTP under that policy and checks that nothing is blocked, that injected inline script, handlers and styles do not run, and that the saved key signs and cannot be exported. The crate's `include` lists the two new files; it did not list qrcode-generator, so a packaged build could not compile.
- A phone sees all its machines in one answer. `GET /api/device/machines` (a `device` grant only) answers `{"machines": [{"machine", "online", "last_seen", "waiting", "working"}]}`: every machine whose last attention frame lists the calling device id, with whether its daemon is linked, when it was last there (its last frame, or when its link went), and the counts of its last frame, `null` when offline. Grants stay one per machine and device: the grant proves the device key and the machine's own `devices` list says the key is paired, so a revoked phone drops out of the answer with the machine's next frame, whichever grant it asks with, and a phone with a key per machine asks once per machine. `push::Sender::heard` is the counts of a machine's last frame, kept with or without an APNs key and cleared by `Sender::left` when its link goes. The relay keeps each machine's last-seen time and device list in memory, and with `--data` in `DIR/machines/<machine id>.json`, written by `Store::flush` once a minute for the machines that said something since, never per frame; 4096 machines, the longest unseen going first.
- The relay keeps a paired phone's notes, sealed by the phone. `GET /api/device/notes` answers `{"notes": [{"id", "updated", "size", "ciphertext"}]}`, `POST` keeps `{"id": <uuid>, "ciphertext": <base64url>}` in place of the note under that id (answering `{"id", "updated", "size"}`), and `DELETE ?id=<uuid>` forgets one (`{"deleted"}`), for a `device` grant only, as `/api/device/mode` is. The relay never has the key: it keeps the bytes, their size and when it took them. Notes are kept by device id, the hash of the phone's key, not by machine, so the same key logged in for another machine reads the same notes; with `--data` each is `DIR/notes/<device id>/<note id>.json`, written as the device records are. A note is at most 4096 bytes (413), a device keeps 200 notes and 128 KiB (429), and 1024 devices keep notes (429 for one more). There is no panic route on the relay, on purpose: a machine acts only on frames a device sealed, so the phone sends `POST /freeze` end to end to each of its machines itself, and `docs/remote-control.md` says why.
- A waiting session reaches the phone as a push. The daemon follows its own cards and sends the relay an attention frame on its `/daemon` link whenever what it says changes (after 1s to settle) and every 25s: `{"type": "attention", "waiting", "working", "items": [{"key", "risk"}], "devices": [...]}`, where an item is a card with `status: approval` and a `pending.id`, `key` is the first 16 bytes of SHA-256 over `bhai-attention-v1`, the daemon's run, the session id and the approval id, in hex, and `devices` are the ids in `~/.bhai/devices.json` not revoked. No title, command, path or session id is in it. The relay answers the `/daemon` upgrade with `x-bhai-relay: attention` and the daemon sends frames only then, so a relay from before keeps its link. The relay tells only the listed devices, so a revoked phone gets nothing: one alert per device for what newly waits (`<n> sessions need you`, keyed by the riskiest new one), for `desk`, `away` and `drive`; `sleep` or quiet hours only when a new approval is `high` risk (`attention::decide`). The counts go to each listed device's `liveactivity` token as `content-state` `{"waiting", "working", "risk"?, "updated"}` (`updated` in seconds since 2001, as Swift decodes a `Date`), at once and at priority 10 when more wait, at priority 5 otherwise, and at most every 10s when only the working count moved (`push::Sender::activity`). `relay::carry_daemon` takes the daemon's `hub::Hub`.
- The daemon keeps an audit log and can freeze the machine. A request that came end to end reaches the daemon with the paired device's id (`x-bhai-device`), and every remote POST is recorded after it is answered in `~/.bhai/audit.jsonl` (mode 600, rotated to `audit.jsonl.1` past 1 MiB) as `{"n", "at", "device", "name", "method", "path", "request", "status"}`, without bodies; `GET /audit?before=<n>&limit=<k>` pages it newest first. `POST /freeze` puts every live session in `ask`, pauses an active goal, clears the queue, rejects a pending approval and interrupts a running turn, answering each step's status per session. Both are allowed through the relay.
- The relay keeps what a paired phone registers and can push to it. `bhai relay --data DIR` keeps one record per device per machine as `DIR/devices/<machine id>/<device id>.json` (written by rename, mode 600 in directories of mode 700, read again at start; a `DIR` others can enter is refused; 64 devices per machine and 4096 in all); without it the records live in memory. `--apns-key FILE.p8 --apns-key-id ID --apns-team ID --apns-topic BUNDLE`, all four or none, make it an APNs provider: an ES256 provider token signed with the key and kept 50 minutes, HTTP/2, `alert`, `voip` (`<topic>.voip`) and `liveactivity` (`<topic>.push-type.liveactivity`) pushes to the sandbox or production service as each token was registered, and a token Apple answers 410 or 400 `BadDeviceToken` for is dropped. New routes for a `device` grant only (403 for a controller, 401 otherwise): `GET` and `POST /api/device/push` (`{"env": "sandbox" | "production", "tokens": {"alert" | "voip" | "liveactivity": hex or null}}`, answering `{"apns", "tokens": {kind: env}}` and never a token), `GET` and `POST /api/device/mode` (`{"mode": "desk" | "away" | "drive" | "sleep", "quiet": {"start", "end", "offset"} or null}`, `away` and none by default), and `POST /api/device/push/test`, which sends the calling device one alert (409 with no alert token, 410 when Apple dropped it, 429, 502, 503 with no key). An alert carries the title `bhai`, a count, the machine id and an opaque key, never session content; a device gets the same key once an hour and at most 10 alerts in 5 minutes. Nothing sends alerts for waiting sessions yet: `push::Sender::alert(machine, devices, alert)` is there for the watcher that will. `relay::serve` takes `relay::Options`.
- The daemon keeps every live session's card in one list a phone follows with one long-poll: a watcher per session long-polls its `card`, and `GET /cards` (allowed through the relay) answers `{"run", "cursor", "cards"}`, each card with `id`, `attached` and `activity` (unix seconds of its last change that is more than `seq`). `GET /events?since=<cursor>&run=<run>&wait=<s>` answers `{"run", "cursor", "events": [{"seq", "type": "card", "card"} | {"seq", "type": "removed", "id"}]}`, waiting up to 25s, and 409 `resync` for another run's cursor or one older than the 1000 changes kept. The same hub is there in process for the relay link.
- A session has a card, what a phone's list shows of it: `GET card` (also allowed through the daemon and the relay) answers `{"title", "project", "folder", "branch", "status", "working", "mode", "model", "goal", "plan": {"done", "total", "current"}, "quota", "pending": {"id", "tool", "command", "options", "rule", "risk"}, "queued", "seq"}`. `status` is `approval`, `working`, `blocked` or `idle`, the first that holds; `options` are `approve`, `approve_exact` when an exact rule is offered, and `reject`. `?since=<seq>&wait=<s>` holds the answer up to `wait` seconds (25 at most) while the session's `seq` is still `since`.
- A session follows live by long-poll, for a phone that can only make requests through the relay: `GET events/poll?since=<seq>&wait=<s>` (also allowed through the daemon, end to end, and on the legacy path once the relay is redeployed) answers `{"cursor", "events": [{"seq", "event"}]}` with the events after `since`, at most 500, waiting up to `wait` seconds (25 at most) for the first, and `{"cursor": since, "events": []}` when none came. A `since` past the newest event (another run) or older than the 4096-event log answers 409 `{"error", "code": "resync", "seq"}`: refetch `snapshot` and poll from its `state.seq`. The daemon gives a forwarded request 35s instead of 25s so a full wait fits.

## 2026-12-17

- `docs/remote-control.md` describes the built design (device keys, `bhai pair`, the device role, what the relay sees on each path, the legacy switch) instead of the planned one, and adds a wire spec a phone app can be written from: encodings, the pair link, pairing, the certificate, the device login, the handshake, key derivation, frames, requests inside frames, error codes and the test vectors, with CryptoKit calls for each step. What is not built yet (live `events` through the relay, end to end through a session's own link, hiding the certificate, push) is listed. The README's remote section mentions `bhai pair`, `bhai devices` and `legacy_controller`.
- `[remote] legacy_controller` (global config, default `true`) says whether a phone holding the machine key, paired with the `--rc` or `/rc` QR, may still control the machine. With it `false` the daemon answers every plain request its link carries 403 (`pair this phone with bhai pair`) while pairing and `/api/e2e` carry on, a session's own `--rc` link stays down, and the TUI no longer shows the QR with the machine key. Meant to be turned off once every phone is paired with `bhai pair`.
- Paired devices control the machine end to end through `POST /api/e2e`: a `hello` (the device's fresh P-256 key-agreement key, signed with its device key over the relay origin, machine id, device id and time, with its certificate) is answered by an `accept` signed by the machine key; both derive AES-256-GCM keys, one per direction, by HKDF-SHA256 over the ECDH secret, salted with the hash of both signed messages. Each request is then a `frame` sealing `{id, method, path, body, content_type}` for the daemon's own routes under a counter (each taken once, within 64 of the highest), and the reply comes back sealed under the same counter. The machine checks `~/.bhai/devices.json` at every hello and every frame (403 `revoked` or `unknown_device`), refuses a hello more than 300s off or seen before, and answers refusals in the clear as `{error, code}` (`bad_signature`, `wrong_machine`, `stale`, `replay`, `unknown_channel`, `bad_frame`, ...). The relay sees the machine id, sizes and timing only. Requests in frames go through the same path as the daemon's plain ones, so request-id deduplication (and once-per-id `POST /sessions/new`), `x-bhai-remote` and every remote limit apply alike. `tests/vectors/e2e.json` pins every byte (with `tests/vectors/check.swift` checking it against CryptoKit), and `relay::serve_on` takes a tap that shows a test everything a relay carries.
- The relay takes logins from paired devices and carries their frames without reading them. `POST /api/auth` with `role: "device"` must sign `bhai-rc-v2` (64-byte `r || s`) with the device key and carry the machine's `certificate`, which the relay verifies against the machine key named in it (whose hash is the machine id), so it keeps no device list; the grant is good only for `POST /api/e2e`, whose body goes down the machine's daemon link as `POST /e2e` and whose answer comes back as is (16 MiB, 8 in flight per device as well as 16 per machine). A device grant on any controller route answers 403, on `/connect` or `/daemon` 401, and a certificate on a `laptop` or `controller` login 401, so a device key can never act as the machine's links or a plain controller.
- `bhai pair` pairs a phone's own P-256 key with this machine: it prints a QR and a `bhai://pair?v=2&relay=...&machine=<id>&key=<machine public key>&name=...` link (no secret), and while it runs the daemon answers `POST /api/pair/{machine}` through the relay (`{v, key, name, nonce, signature}`, signed by the device) with its own nonce and signature; both screens show a 6-digit code hashed from both keys and nonces, and `y` on the laptop records the device in `~/.bhai/devices.json` (mode 600) and certifies it, which the phone collects from `GET /api/pair/{machine}/{pairing}` (202 waiting, 200 with the certificate, 403 refused, 404 expired). Requests expire after 5 minutes, at most 4 wait and 20 are taken per `bhai pair`, the relay allows 20 pairing calls a minute per address, and pairing is closed (409 `pairing_closed`) unless `bhai pair` runs. `bhai devices` lists paired devices and `bhai devices revoke <id|name>` revokes one. `aws-lc-rs` (already under rustls) is now a direct dependency.
- A relay login may sign the relay's origin: `POST /api/auth` takes an optional `origin`, and with it the signed string is `bhai-rc-v2\n<origin>\n<role>\n<nonce>`. The relay refuses it (401 `signed for another relay`) unless `origin` is the one it was reached at: `Host`, under the scheme a loopback proxy gives in `X-Forwarded-Proto`, else `http`. bhai's own links sign v2 and fall back to `bhai-rc-v1\n<role>\n<nonce>` when a relay from before refuses it; v1 is still accepted for `laptop` and `controller`.
- A pending approval (`pending` in `GET state` and `snapshot`) carries `risk`: `{"level": "low" | "medium" | "high", "reason": "..."}`, from a deterministic classifier over the tool and its summary (`risk::classify`, no model call). Low is reading, listing, searching, testing or building inside the project; high is deleting, pushing, network egress (`curl`, `ssh`, `git pull`, `fetch`), writing outside the project, privilege (`sudo`), package installs and shell config; anything else, a command it cannot read included, is medium.
- A remote approval may remember only the exact command: `POST /approve` with `"remember": "prefix"` through the relay (either link) answers 403, as `/allow` does, since a prefix rule lets later commands run without asking. `"exact"` and plain approvals are unchanged, and the terminal may still remember either.
- `docs/remote-control.md`: the parts (machine key, relay, daemon, per-session links), how login works, what the relay sees today (everything), what a paired key can and cannot do, the daemon, folder roots, and the planned end-to-end design (device keys, signed requests, encryption, a page the relay cannot change) marked as planned. The README's daemon paragraph links it and no longer says `--rc` always opens its own link.
- A transcript index for a phone agent that reads each turn's answer and opens single items. Two session routes, also allowed through the relay and the daemon: `GET transcript/index?since=<turn>` answers `{"turns":[{"turn","prompt","final","working","items":[{"n","kind","label","chars"}]}],"seq"}`, where a turn starts at each user or automatic prompt (entries before the first are turn 0), `prompt` is at most 500 characters, `final` is the turn's last assistant message at most 2000, `working` is true only on the last turn while the session works, `label` is the first non-empty line at most 120 (a tool call is `tool: summary`) and `chars` the full length; `GET transcript/item?n=<index>` answers `{"n","kind","text","truncated"}` with at most 20000 characters, 404 past the end. `kind` is one of `user`, `automatic`, `message`, `commentary`, `reasoning`, `tool_call`, `running`, `tool_output`, `diff`, `rejected`, `error`, `failed`, `info`, `done`, `summary`; `n` indexes the same entries `snapshot` returns.
- Saved sessions through the daemon. `bhai daemon` serves `GET /saved?folder=<path>` and the relay `GET /api/saved?folder=<path>` (400 without a folder, 403 outside `[remote] roots`, 503 with no daemon): `{"sessions":[{"id","title","project","updated","items"}]}`, newest first, at most 50, where `title` is the user-set name else the first prompt, `project` the canonical folder and `updated` the file's RFC 3339 time in UTC. `POST /api/sessions` (and the daemon's `/sessions/new`) also take `"resume": "<saved id>"`, which starts a detached session resuming that saved session of `folder` (404 when the folder has no such session, 409 when it is already running), and `"mode": "ask" | "auto"` (anything else, `bypass` included, is 400; without it the config's default holds, and an untrusted project still runs `auto` as `ask`). Other unknown fields are still refused.
- `cargo deny check advisories` passes. Targeted lock updates fix RUSTSEC-2026-0382 (rustls-webpki 0.103.17), -0383 (webpki-root-certs 1.0.12), -0414 and -0433 (pulldown-cmark 0.13.6), -0592 (url 2.5.9), -0649, -0650 and -0659 (serde_json 1.0.157), and move off yanked serde 1.0.229, chacha20 0.10.1 and pin-project-lite 0.2.17. `deny.toml` ignores, with reasons, chrono being unmaintained (-0543) and two rmcp advisories fixed only in rmcp 3 (-0457, the OAuth client's SSRF filter; -0462, unbounded Streamable HTTP bodies), and drops the bincode ignore no longer matched.
- The relay no longer passes a machine's reply status or type through as is: a status outside 200 to 599 becomes 502, and a content type other than JSON, plain text, octet-stream, event-stream or a non-SVG image becomes `application/octet-stream`, so a hostile machine cannot answer a phone with an upgrade or a page on the relay's origin. `relay::tests::abuse_is_refused_before_it_reaches_a_machine` drives an in-process relay with raw requests and a hand-written daemon: encoded and doubled `..`, `%2f`, `%3f`, `%00` and double slashes in the route or the session id, a non-UUID request id, garbage and binary daemon frames, and bodies past the API and auth limits are refused before the daemon sees anything.
- A remote `/upload` (through the relay, either link) refuses files that tools run or read as commands with no one opening them, compared without case at any depth: `Makefile`, `GNUmakefile`, `justfile`, `build.rs`, `Cargo.toml`, `package.json`, `.npmrc`, `.yarnrc(.yml)`, `.envrc`, `.env`, `setup.py`, `setup.cfg`, `pyproject.toml`, `conftest.py`, `tox.ini`, `noxfile.py`, `Rakefile`, `Gemfile`, `CMakeLists.txt`, `build.gradle(.kts)`, `pom.xml`, `.gitmodules`, `.gitattributes`, `.pre-commit-config.yaml`, `.gitlab-ci.yml`, `AGENTS.md`, `AGENT.md`, `CLAUDE.md`, and anything under `.git`, `.github`, `.gitlab`, `.cargo`, `.bhai`, `.claude`, `.codex`, `.vscode`, `.idea`, `.husky`, `.direnv` or `.devcontainer`. 403; local uploads are unchanged.
- The relay verifies a login signature only as ECDSA P-256 with SHA-256, what bhai signs with, rather than with any algorithm the TLS provider can verify (which let a P-256 key sign with SHA-384 too).
- Remote controllers cannot widen what runs without asking: through either a session's own relay link or the machine daemon, `POST /mode` to `bypass`, `POST /trust`, `POST /allow`, and `/trust` or `/allow` sent as a prompt answer 403 `not from remote control: ...`. Both carriers mark what they forward with `x-bhai-remote`; the terminal and local clients are unaffected. `auto`, `/untrust` and every other command stay open.
- A `--rc` (or `/remote-control`) session leaves remote control to the machine daemon while the daemon is linked to the same relay, which it now records as `linked` in `~/.bhai/daemon.json`. The session waits up to 5s at start for a daemon it just started to link, checks every 10s after, and opens its own link only when no daemon carries it; a private session, which the daemon cannot list, always uses its own. A session's own link now sends its title and project as percent-encoded `x-bhai-title` and `x-bhai-project` headers rather than in the `/connect` query, with empty query values so an older relay still accepts it; the relay prefers the headers and reads the query when they are absent.
- A session's own `--rc` link reads the machine key from `~/.bhai/control-key.pem` again on every reconnect, as the daemon's does, so a rotated key takes effect without restarting the session; it keeps the key it started with while the file cannot be read. `relay::Control::start` takes the key path.
- A session on a terminal host no longer asks for keyboard enhancement support; it pushes disambiguated keys outright. Started with nothing attached, or behind a terminal that does not answer, it used to wait out the 2s query and come up without shift+enter.
- The background probe reads the terminal's reply for its full 250ms again: Darwin's `poll` on `/dev/tty` reports it invalid at once, which the previous fix took as the end of the wait, so a reply later than the first read was missed. It now reads without blocking and naps 5ms between reads.
- `bhai daemon run` reads the PATH the user's shell sets up once at start (`$SHELL`, else the user database's shell, run as `-i -l -c` with a 5s limit) and starts sessions with it, so a session started from the phone finds what a terminal would; if that fails it falls back to its own PATH, the installing shell's under launchd or systemd. `terminal_host::start_detached` takes the environment to add.
- A terminal socket path refused for one of its ancestors names that ancestor and why: a symlink (with where it leads, and to set HOME to a path with none), not a directory, another user's, or writable by others.
- When a second daemon with the same machine key links, the relay logs which address and hostname replaced which, and closes the old link with code 4001 and the reason. The replaced `bhai daemon` logs it every time, naming the key file, and waits 30s before linking again, doubling for each replacement in a row up to 15 minutes, so two daemons on one key no longer swap the link every second.
- A stopped session leaves nothing in `~/.config/bhai/active`: its record goes as soon as a signal starts the wind-down, a second signal that kills it outright removes the record and lock first, a clean end removes the `.lock` beside the `.json`, and `bhai daemon`'s stop clears both after a SIGKILL.
- A failed `bhai attach` no longer ends the session it reached. Repainting for a newly attached terminal used ratatui's `Terminal::clear`, which asks the terminal for the cursor position, so a client that never answered (a script on a pty, a dying terminal) failed the session after 2s; the repaint now clears without asking. The background probe before a session starts no longer blocks forever on a tty that reports readable with nothing to read. `tests/attach_pty.rs` attaches through ptys that never answer: hung up, sizeless (refused, `invalid terminal size`) and killed attaches all leave the session minimised.
- `tests/remote_daemon.rs` runs a relay, two machines' daemons and an older `--rc` session as real binaries on a fake backend: a phone starts a session with a prompt, sees the reply, finds it listed (and `bhai ls minimised` on the machine lists it), stops it and sees it gone; a folder outside the roots gets 403 and `mode` 400; each phone sees and reaches only its own machine's sessions; new and stop without a grant get 401; the `--rc` session is listed once, by its own link, and driven through it. `relay::login` is public for it.
- The relay caps per address and per machine, not only in all: 16 outstanding challenges per address; 64 live grants per machine and per address, past which the oldest grant goes rather than the new login; 64 session links per machine; 16 requests in flight per machine (256 in all, up from 32). The address is the peer's, or behind a loopback proxy the last `X-Forwarded-For` entry, which the proxy wrote; `bhai relay` now serves with connect info. The default body limit is 1 MiB (uploads are read by the handler after the grant check), and WebSocket messages are capped at a base64'd 16 MiB body plus room for the JSON.
- `bhai daemon install|uninstall|status`: a launchd LaunchAgent (`bhai.daemon`, KeepAlive, RunAtLoad, AbandonProcessGroup, the installing shell's `PATH`, logs in `~/Library/Logs/bhai-daemon.log`) or a systemd user unit (`bhai-daemon.service`, `Restart=always`, `KillMode=process`). `bhai daemon run --relay URL` overrides the configured relay. `--rc` and `/remote-control` start the daemon when none runs (kickstarting the login service if installed, else a detached `bhai daemon run --relay` logging to `~/.bhai/daemon.log`), unless `BHAI_NO_DAEMON` is set, and keep their per-session link.
- `bhai daemon` dials the relay: one WebSocket per machine at `/daemon`, logged in with `~/.bhai/control-key.pem` as `laptop` (so existing phone pairings reach it), its hostname, `[remote] name` and version sent in the first frame rather than the query string, the relay from `[remote] relay` (else `remote_control_relay`) and the key read again on every reconnect, with backoff from 1s to 60s. Requests on the link are answered concurrently from the daemon's own loopback routes, POSTs deduplicated by request id.
- The relay takes machine daemons, one per machine id, a newer link replacing the older. Under the controller grant: `GET /api/sessions` merges per-session links (`via: "session"`, which win for the same id) with the daemon's list (`via: "daemon"`) and adds `daemon` (`null`, or `{online, hostname, name, version}`); `POST /api/sessions` `{folder, prompt?, model?, effort?}` with a required UUID `x-bhai-request-id` starts a session (503 `machine daemon is offline` without one); `POST /api/sessions/{id}/stop` stops one; `GET /api/folders` passes the daemon's folders; `/api/sessions/{id}/{route}` goes to the session's own link if it has one, else through the daemon. Session ids are checked as the peer registry's (letters, digits and `-`, up to 80) rather than as UUIDs, for per-session links too. Bodies are read only after the grant is checked, 1 MiB at most except `upload`.
- `bhai daemon run` is the one process per user (locked by `~/.bhai/daemon.lock`) that the phone reaches. On loopback behind a token (written with its port to `~/.bhai/daemon.json`, mode 600) it serves `GET /sessions` (every live session in the peer registry: id, title, project, working, attached), `POST /sessions/new` `{folder, prompt?, model?, effort?}` (a minimised terminal-hosted session in a folder under `[remote] roots`, 403 otherwise; once per `x-bhai-request-id`; no mode or trust), `POST /sessions/{id}/stop` (SIGTERM to the pid a live session reports, SIGKILL after the 10s wind-down and 5s more), `GET /folders` (the roots and up to 30 project folders under them with saved sessions, newest first) and `GET /info`, and forwards `/sessions/{id}/{route}` to the session with its token for the routes the relay allows. `bhai daemon status` says whether one runs. Sessions it started keep running when it stops.
- `[remote]` in the global config: `roots` (folders, `~` allowed, a phone may start sessions under; none means none), `relay` (the relay `bhai daemon` dials, else `remote_control_relay`) and `name` (what the phone calls this machine, else the hostname). A project file's `[remote]` is ignored. `machine::folder` resolves a requested folder, typed with `~` or a trailing slash, and refuses `..`, paths outside the roots, symlinks that lead out and non-directories.
- A session can start on a terminal host with nothing attached (`terminal_host::start_detached`, the hidden `__terminal-host-detached` flag), the state `/minimise` leaves one in, so it lists as minimised in `bhai sessions` and `bhai attach <id>` reaches it. A failure before any terminal saw it stays beside the socket for the starter to read. Socket ancestors may now be root-owned sticky directories such as `/tmp`.
- A live session's record in `~/.config/bhai/active` carries its pid, and `/info` answers it; the control routes it serves under `/session` on that port are tested against a missing or wrong token, an `Origin` and a foreign `Host`.

## 2026-12-16

- `wait` can keep a goal parked on one command exit, a monitor result or a deadline, without model calls for intermediate observations.

## 2026-12-11

- The terminal stays open with `codex login` instructions when Codex is signed out. Unexpected terminal disconnects are reported separately from detach, and reattach retries briefly while the old connection closes.
- Resume recovers a transcript ending in a partial UTF-8 character and refuses to truncate a file that changed after it was read.

- New sessions without a configured model use the newest Sol model available to the signed-in Codex account at medium effort by default. If no Sol model is available, the terminal offers a model picker and headless runs explain how to select one.

## 2026-12-03

- Paused and blocked goals no longer prevent tools from handling fresh user requests. The goal stays stopped until properly resumed.

## 2026-12-02

- The relay composer runs session commands and loaded skills rather than sending slash commands to the model. `/help` lists the supported commands; terminal-only and unknown commands are refused. Command results and argument errors appear in the web notice.
- `/prompt-history` opens the searchable prompt history, with a pick returned to the input for editing. The command itself is not saved in the history.

## 2026-12-01

- Project instruction discovery loads `AGENT.md` alongside `AGENTS.md`, from the project root down to the working directory.

## 2026-11-28

- `/hooks` with no arguments now lists the hooks in force, one file at a time: each line gives the event, the matcher, the handler kind and what it runs (a command, URL, MCP tool or prompt, cut to one line), with async, model and timeout. Events bhai does not fire yet are marked, a project file is shown as held back until `/trust` covers the project, and a file that fails to load is named with its error; the usage text for `/hooks import` follows. The same text, with secrets redacted, is served at `GET /hooks` on the debug server behind the token. It is refused from `bhai attach`, as import is, and it does not show hooks carried in an agent file's frontmatter. `hooks::WIRED` now lists the 21 events bhai fires, and an end-to-end test runs one session on the fake backend through all of them, checking each input for the common fields and the ones Claude Code's hooks reference documents for that event. That turned up one mismatch, now fixed and visible to existing hooks: `PostToolUse` and `PostToolUseFailure` carry `duration_ms`, success no longer sends `error: null`, and failure sends `error` and `is_interrupt` in place of `tool_response`. Reference fields bhai has no source for yet (`prompt_id`, `effort`, `session_title`, `command_source`, `mcp_server`, `background_tasks`, the pricing fields) are still left out.
- Hook matchers now follow Claude Code's rules: empty or `*` matches every name, a matcher of only letters, digits, `_` and `|` is a list of exact names, and anything else is a regular expression that may match anywhere in the name. No regex crate is a direct dependency, so `hooks/pattern.rs` is a small backtracking matcher with a step budget and a cap of 512 nested repeats, so a pathological matcher or a very long name fails to match instead of hanging or overflowing the stack. A matcher that is not a valid expression (`Bash|*`) still rejects the whole hooks file. Every handler an event matches now runs at once, each under its own deadline, and their answers apply in config order, so the outcome is the same as running them one after another; a handler listed twice runs once, a command by its text and an HTTP hook by its URL. `"async": true` on a command hook runs it in the background: its decisions are dropped, and its `additionalContext`, `systemMessage` and any failure notice wait in the session scope until the next `UserPromptSubmit`, and are lost if that prompt is blocked. A subagent file can carry a `hooks:` block in its frontmatter, read by a new nested reader, `frontmatter::tree`; those hooks run only inside that child, not its own children, with `Stop` fired as `SubagentStop`, and only for files under `~/.config/bhai/agents`, a protected path; a block anywhere else is refused with a notice. Skill frontmatter hooks are not honoured, since no skill root is protected or covered by trust. `/hooks import` copies the hooks in `~/.claude/settings.json` into `~/.config/bhai/hooks.json`, and `/hooks import project` copies the project's `.claude` settings into `.bhai/hooks.json`, which the trust hash covers, so imported project hooks stay off until `/trust`. The import runs only from that command and not from `bhai attach`, drops groups bhai cannot run (`asyncRewake`, `once`, `if`, `shell`) and names them, strips `statusMessage`, and never adds a group twice.
- Hook files can now use the `mcp_tool`, `prompt` and `agent` handler types, shaped as Claude Code's. An `mcp_tool` handler (`server`, `tool`, `input` with `${path}` substituted from the event input) runs as a synthesized `mcp_call` through the same `execute()` the model's calls use, so the rules, the judge and the approval prompt decide it, and its text is read like a command's stdout. A `prompt` handler (`prompt`, `model`, `continueOnBlock`) makes one tool-less call on a child conversation of the session model, so the cached prefix is untouched; `$ARGUMENTS` and `\$` are handled, and the input is appended when the prompt never asks for it. An `agent` handler does the same with `read` and `bash`, each call going through the permission policy, in at most 50 model calls. `ok: false` acts per event: `Stop` and `SubagentStop` keep going unless the reason says `impossible`, `PreToolUse` is denied, post-tool events get the reason as context, and prompt, batch and task events are blocked; `PermissionRequest` and `PermissionDenied` never call a model. Prompt and agent handlers load only on the events Claude Code allows them, and a file using them elsewhere is refused; their timeouts default to 30s and 60s. The backends ride on `hooks::Scope`, so children inherit them, and follow the model `/model` last switched to. While any handler runs a task-local flag stops hooks from firing or reloading. Limits: an MCP failure, a timeout or an unparseable verdict is only a notice, never a decision, so a `PreToolUse` safety prompt that times out lets the call through; every hook is off inside a handler, so the user's own `PreToolUse` and `PermissionRequest` guards never see an agent handler's `bash` calls or the `mcp_tool` call; a `PreToolUse` or `PostToolUse` refusal without `continueOnBlock` sets `halt` but does not end the turn yet; a hook agent inside a child worktree reads and runs in the checkout; hook model calls add no usage to the totals; handlers run one after another rather than up to 12 at once; and there is no setting for a separate cheaper hook model.
- Eight more hook events fire instead of loading with a "not yet wired" notice. `InstructionsLoaded` runs for each instruction file at session start or clear, with `memory_type` (`User`, `Project` or `Local`) and a `load_reason` of `session_start`, or `include` with `parent_file_path` for an `@` import; a file edited or added mid-session fires with `changed`, a bhai-only reason. `PreCompact` and `PostCompact` bracket the summary step (matcher `manual` for `/compact`, `auto` otherwise), not plain eviction of old tool outputs: a `PreCompact` block skips the summary but keeps any eviction, an overflowed request still errors, and its plain stdout (capped at 10,000 characters) joins the summary instructions; `PostCompact` gets `compact_summary`. `PreModelSwitch` and `PostModelSwitch` run around a `/model` switch to a different model, with `context_tokens` and `prompt_cache_warm` but no cost fields; exit 2, a block, a deny, an ask or a timeout (30s default) keeps the current model, through a new `AgentEvent::ModelKept` that puts the displayed model back, and `PostModelSwitch` context reaches the next turn. `SubagentStart`'s `additionalContext` opens the child's conversation, after the inherited prefix for a fork. `TaskCreated` and `TaskCompleted` fire for `update_plan` steps added or newly completed, with the step's name as both `task_id` and `task_subject`, and a block refuses the whole plan update. `continue: false` is ignored on the Task events, `PreCompact` and `PreModelSwitch`. `WorktreeCreate`, `WorktreeRemove`, `ConfigChange` and the workspace watch, teammate and elicitation events are still not fired.
- `bhai attach --ssh` no longer sticks on a local port another process took while ssh was down. Before each restart the tunnel checks that its port can still be bound and moves to a free one if not, and it also moves when ssh's stderr says `Address already in use` or `cannot listen to port`. `Tunnel::local()` is now a watch of the current port in place of the `local` field, and `Remote` builds each request URL from it, so the attached view follows the move. On the server, `/steer` takes an optional `request` id and `/retry` an optional `{"id"}` body, each answered once per id through the same helper `/prompt` uses, and an id reused for a different request gets a 409; `/snapshot` lists `"idempotent": ["prompt","steer","retry"]`. attach always sends the ids but resends a steer or retry that got no answer only when the snapshot lists both, so an older server still gets the "may not have reached" error. Tested against a fake ssh only, never a real sshd; the ids are kept in memory, never pruned, and lost when the server restarts, so a resend after a restart can run a retry twice.
- A `bhai serve` that was SIGKILLed no longer leaves its sessions running out of reach. The daemon now keeps a record of each running session in `.bhai/serve/<id>.json` under its root (the pid, whether it was the default, and the options it was opened with), flock'd while it runs and removed while still locked when the session ends, so a clean stop leaves none. At start, `Daemon::recover` takes up each record no live daemon holds: a session still alive (its session file locked, its pid leading its own process group) gets SIGTERM, then SIGKILL after the usual wind-down, and recover waits for the session-file lock to go; then each is resumed with `--resume=<id>`, and the dead daemon's default takes the place of a new `--open` session. A record never carries `trust`, so a record planted in a cloned repo cannot resume a session with `--trust`; a resumed session still counts as trusted when the store's hash matches. Recovery takes only ids of ASCII letters, digits and `-`. Headless runs that stay up (not `exec` or workflow) now make the tui's one naming call on the first prompt, `/state` carries `title`, and `/sessions` names a session by its user-set name, else the generated title, else its first prompt. The fake backend answers `-title` requests outside its queue. Limits: no run under real systemd yet, where `KillMode=mixed` normally leaves recovery only dead pids to resume; a resumed session gets the mode and model it was first opened with, not ones changed later through the routes, and loses its generated title until its next prompt, since titles are not saved; recovery only reaches records under the root the new daemon runs in; a planted record can still name any `project` and `pid`, though the pid is signalled only when it holds a real session file's lock; `.bhai/serve/` is not in `.gitignore`; a record whose resume fails is already deleted, so that session is not retried; and `serve` without `--open` still makes a recovered default the default.
- Hooks now fire on session, prompt, permission, tool-batch and stop events, not only around a tool call. `SessionStart` (matched on `startup`, `resume` or `clear`) and `SessionEnd` (`clear`, or `other` on exit) bracket the session; `UserPromptExpansion` (matched on the skill name) and `UserPromptSubmit` see only prompts the user typed and can block them; `PermissionRequest` fires before an approval prompt and can deny it through its `decision` object or `continue: false`, never through exit 2, and its `allow` never bypasses the policy; `PermissionDenied` hears what auto mode refused, and its `retry` only adds a hint before the call is judged again, ignored when the judge gave no verdict; `PostToolBatch` gets every call of a response with its output and can add context or end the turn; `Stop` and, inside a child, `SubagentStop` can keep the turn going with `decision: "block"` or `additionalContext`, at most 8 times a turn with no reset on tool calls; and `StopFailure` hears why a turn failed, with the last assistant message. `UserPromptSubmit`, `Stop` and `PostToolBatch` ignore matchers, as Claude Code does. Every input now carries `permission_mode`, `session_id` and `transcript_path`, and inside a child `agent_id`, `agent_type` and `agent_transcript_path`, from a task-local `hooks::Scope` that the loop and `run_child` set and detached children inherit. `SessionStart` and `UserPromptSubmit` context reaches the model as a developer note, and `sessionTitle` retitles the session. `continue: false` ends the turn from a prompt, batch or stop handler, and an interrupt beats any handler. `SessionEnd` can now run on a real exit: `Session::end` interrupts a running turn, sends the new `Control::End` and waits up to `END_WITHIN` (65s), and the four exits in `cli.rs` call it; its handlers default to 1.5s and are capped at 60s. Limits: on `PreToolUse`, `PermissionRequest`, `PostToolUse` and `PermissionDenied`, `continue: false` and `decision.interrupt` deny or block the one call but do not end the turn; `SessionStart`'s `continue: false` is ignored; `UserPromptSubmit` does not fire for a prompt steered into a running turn or typed into a child pane; every exit sends `SessionEnd` reason `other`; `StopFailure` knows only `authentication_failed`, `invalid_request` and `unknown`; the compact and fork `SessionStart` sources, `suppressOriginalPrompt`, `initialUserMessage`, `watchPaths` and `reloadSkills` are not there; a prompt a hook blocks is dropped rather than kept for editing; a child's final report after a `SubagentStop` continuation holds both answers; and `hooks.json` is read from disk again on every event.
- `bhai attach` now reads the served session's skills, models and call readout instead of this machine's or none. The server has two new routes behind the same token, Host and Origin checks: `GET /skills` gives each skill's name, description and source root, never its path on the server, and `GET /models` gives the server's own backend catalogue from `models::load`. The session holds the run's skills and Ollama URL, set at startup and kept current by the tui's skill watcher, or by a watcher of its own on a headless run. An attached view reads `/skills` on connect, reseed and reconnect, so `/skills`, slash suggestions and a served `/<skill>` use the served list, and `/model` asks the server's `/models`; a server without either route keeps the previous list or falls back to this machine's catalogue with a note saying why. `State` carries a new `readout`, updated in `Session::publish` from events so `/snapshot` holds it at the same seq: the last call's cache break, the last judged cache hit, the stall flag, the call the judge is deciding, whether a call is streaming, the prompt estimate, the newest output samples and the input timing. So an attached view shows the cache break, judge cache misses, tok/s and a call in flight at once rather than at the next event, and a local view that lags keeps them across a resync. Limits: `/models` has no offline test, since `models::load` asks the real backends, and it asks Codex then Ollama with 10s each against the client's 10s request timeout, so a slow catalogue falls back with a misleading `unreachable`; the readout's waiting and output-quiet timers restart from when the snapshot is read; an attached prompt is forwarded expanded, so the served transcript shows `Use the \`x\` skill.` rather than `/x`; against a server older than snapshot children the title still waits for the next event and child entries lose their tool and rejecter; and prompts queued behind a turn are covered end to end only at the session level.
- A `recall` fetch by call id or item number no longer reads the whole session file each time. A `sessions::Index` holds each item's byte offset and length and the item numbers for each call id; it is built on the first fetch and extended from where it stopped on later ones, kept per path in a process-wide map in `recall.rs`, since the registry is rebuilt every turn. The build reads only `type` and the call ids from each line and falls back to a full parse when that fails, so items are numbered exactly as `all_items` numbers them. A half-written last line waits for the next refresh, and the index is rebuilt from the start when the file is shorter than indexed or its last indexed line changed (first and last 64 bytes compared). A workflow step under a saved session already reads its parent record through the step transcript path; a `--workflow` run saves no conversation, so recall there now says the parent has no saved record yet instead of claiming the agent has no parent. Limits: search still streams the whole file, since it reads every item's text; no parent record is written for `--workflow` steps, as it would leave an empty session that a bare `--resume` picks up; the index map is never evicted, `Writer::erase` included, so a long process keeps about 16 bytes per item for every transcript it recalled; and a line that is a JSON array starting with `"item"` would be counted as an item, though bhai never writes one.
- A fan-out workflow step that declares `output: json` now leaves its objects as one array, which later steps read as `{{steps.<id>.items}}`. Before, any field reference on a fan-out was a load error. Each element is `{item, output}`, in list order; the item is there because an instance that failed under `on_fail: continue` is left out rather than leaving a gap, so position alone would not say whose object is whose. A fan-out that listed nothing leaves `[]`. Any other field on a fan-out is still a load error, now pointing at `items`, and `items` on a fan-out without `output: json` is refused as before. A step that answers once is unchanged, so `items` there is an ordinary field of its object. Limits: `items` is a reserved name on a json fan-out, not a separate syntax; a skipped fan-out (its `when` failed, or the budget stopped it) leaves `{{steps.<id>.items}}` unfilled, as single-step fields are; a `when` on it compares the serialized array as text; and the empty-list case is tested only through `render`, not a full run.
- ctrl+x in a subagent pane now asks before it stops the child. The first press arms a stop for the open child and the panel's bottom hint turns red, `ctrl+x again to stop`; a second ctrl+x on the same child within `STOP_WINDOW` (3s) stops it, and any other key or the window lapsing disarms it, as `x` does in the bg list. The check lives in the app, so an attached view asks the same way and sends nothing to the served session until the second press, which sends `InterruptChild`. The `/children/{id}/interrupt` route itself still has no confirmation, and on a child that has already finished the first press arms silently, the second saying it has finished.
- A workflow step can now be retried, as `retries: <n>` on the definition or on a step, the step's value winning and capped at 3. The case it is for is an `output: json` child that wrapped its object in prose, which failed the step and, under `on_fail: stop`, the run. A chunk is one `join_all`, so its failed instances get another launch together in a second pass, and each retry prompt says why the last answer was refused, since the child is a fresh one. A retry is weighed against the budget like any launch, and is not made once the run is interrupted or a sibling in the same chunk has failed under `on_fail: stop`. The cache stores only an answer the step accepts, under the first attempt's key, so a refused answer is never stored; a cached answer the step now refuses counts as a failed first attempt when the step has retries. The plan line shows each step's retries and the report says `ok after N retries` or `failed after N retries`. With `retries: 0`, the default, nothing changes. Limits: the failure rate it targets is unmeasured, since no real workflow run exists to count from; a refused cached answer is reported as `ok after 1 retry` although no live launch failed; when every retry fails, the stale refused cache entry stays and each later run spends a retry on it again; and a retry refused because the run was interrupted makes a stopping step report `step failed` rather than the interrupt.
- The approval box now fits narrow terminals. Its height is counted at the width it draws (screen width minus 2, not minus 4), so the blank row it left at 40 columns is gone. The `[a]`/`[p]` remember choices wrap to the box width instead of being cut at the border, so the rule being remembered (`Edit(/src/lib.rs)`) stays readable, and a click anywhere on a wrapped choice picks it. A `[+N lines hidden]` marker too wide for the box keeps the count and drops its hint. `bhai attach` draws with the same ui, so it gets the fix, and its test now checks that a diff preview reaches the attached session. Limits: the "press again" hint on an armed key is still cut when the rule's last row nearly fills the width; a scroll note that is itself wider than the box is still cut; and when the box is capped at half a short screen and the choices wrap to many rows, the last rows are clipped.
- On a light terminal, fenced code is now drawn in `InspiredGitHub` when the config names no `code_theme`; before, it was always `base16-ocean.dark` unless set by hand. At startup an interactive session (stdin and stdout a tty, `TERM` not `dumb`) opens `/dev/tty` raw and sends OSC 11 followed by a DA1 request, which every terminal answers, so one that ignores OSC 11 (or a tmux that drops it) ends the wait at once instead of at the 250ms timeout; the tty settings are put back afterwards. A reply whose luma (Rec. 709 weights) is above the midpoint counts as light. A theme named in the config always wins. The native session's frontend asks while it holds the real terminal and passes the answer to the session on its pty as `BHAI_BACKGROUND`, which tool children never see; the session itself never asks, since nothing may be attached to its pty yet. Headless, `exec` and workflow runs do not ask. Limits: the query still runs when `code_theme` is set, costing one round trip and at most 250ms on a terminal that answers neither request; keys typed between the query and the reply are dropped, bytes after DA1 in the same read included; only `rgb:` replies are parsed, so an `rgba:` one (some kitty or foot configs) falls back to dark; a native session reattached from another terminal keeps the background seen at launch; a `BHAI_BACKGROUND` in the user's own environment overrides detection on the non-native path; and no real light terminal or tmux run has been checked, only offline tests.
- The compaction summary call now caps its output at `compact::SUMMARY_OUTPUT` (16,000 tokens) against a summary asked to be about 1,000, sized well above it because both backends count reasoning toward the cap. `Model::capped` returns the same conversation with each call capped: Codex gets `max_output_tokens`, Ollama gets `options.num_predict`. The cache guard does not hold the cap fixed, so the capped call still reads the cached prefix, and a 400 that names `max_output_tokens` is retried once uncapped. A summary that stops at the output limit is now refused, so the existing failure path keeps the history; before, a cut-off summary was installed silently. Limits: gpt-6 auto compaction runs on the server and never takes this path, only other models and `/compact <asked>` do; summaries landing near 1k tokens on a long session are unchecked live, the two-turn run gave 82 and 28; the Ollama cap is tested offline only; on the WebSocket the capped body goes whole rather than as a `previous_response_id` delta, which costs upload bytes only; any 400 naming `max_output_tokens` triggers the uncapped retry, context overflows included; and an Ollama `length` stop from a full context window is also refused, with the error still saying output limit.
- A `bash` command run without a tty now writes stdout and stderr into one pipe, so its output arrives in the order it was written, the way `2>&1` shows it. Before, the two streams went to separate pipes and the result printed all of stdout and then all of stderr. One reader feeds one kept buffer, the trailer counts lines from that one stream, and the spill file and the redactor see it whole, so a secret split across a stdout write and a stderr write is now one value to redact. The parent drops its copy of the write side after the spawn, as the tty path already did, so the pipe ends once the command's copies close. The tool description still says `combined stdout and stderr`, so the cached prefix is unchanged. Limits: the inline head and tail are still `MAX_OUTPUT/4` each, so a command now keeps at most half of `MAX_OUTPUT` inline where two busy streams used to fill all of it, though stdout alone keeps what it did.
- `/context` and the other control requests are now answered while a workflow or a compaction runs, the `/compact` pass and the one after a turn over the trigger included. Before, the idle loop awaited that work without reading the control channel, so every request queued behind it and `/context` hung until the work ended. The turn's select against the channel is now one helper, `answering`, that the turn, the workflow and both compaction passes share. `/context` is answered from the history as the work found it: a clone taken before a compaction, which rewrites history in place, or the live history for a workflow. `/fast`, memory settings and `/goal` apply as they do mid-turn, and everything else gets the existing refusals; a `/compact` sent during a workflow or a compaction is refused as `a turn is already running` rather than deferred, though the session already blocks it while busy. Limits: the compacted copy made while idle (the fork pass) still does not read the channel, so `/context` waits for its summary call; and no test drives `/context` during a workflow, only during the two compaction passes.
- A Codex call whose stream keeps sending bytes but no events now ends instead of hanging. Before, the idle guard reset on any byte, so SSE `: ping` comments or WebSocket pings could hold a call open forever. Both transports now track when the last parsed event arrived, and once `STALL_CEILING` (600s) passes without one the call fails as retryable with `stream sent no events for too long`, so the normal retry path takes over; on the WebSocket the socket is dropped first, so the retry does not read off a half-dead connection. `IDLE_TIMEOUT` (300s) still ends a stream that goes fully silent. The read loops moved out of `respond` into `read_sse` and `read_ws`, so tests drive them with a fake stream under paused time. Limits: 600s is a guess, not checked against real streams, so a long reasoning phase that sends only keepalives for over ten minutes would now be cut and retried; any parsed event rearms the ceiling, `response.in_progress` included, so a backend that repeats such an event as a keepalive still holds the call open; Ollama streams keep the plain byte-reset guard; and there is no per-call deadline for the ceiling to fold into yet.
- `edit` now refuses a file that changed on disk since the model last read it, says `<path> changed on disk since it was last read. Read it again before editing.` and leaves the file alone. `read`, `write`, `edit` and `apply_patch` share one map per registry of each file's mtime and length, keyed by canonical path, so a read through a symlink and an edit of its target count as one file. `read` records the file just before it reads it, so a write that races the read leaves the old record; `write`, `edit` and `apply_patch` record after their own write, so the model can edit again without reading again. The whole edit is refused, not only the fuzzy match. A file never read is not checked, as before, and one deleted since the read is left to `edit`'s own read error. Limits: a formatter or `sed` run through `bash` makes the next edit fail until the model reads the file again; a child agent builds its own registry, so a child's edit makes the parent's next edit of that file fail; the check runs after approval, so an approved edit can still be refused as stale; a change within one mtime tick that keeps the length is missed; and a `read` that fails with an offset past the end still records the file.
- `write` and `edit` no longer truncate a file and write into it. Both now go through `patch::replace`, which writes a hidden temp file beside the target, gives it the original's mode before any text goes in, syncs it and renames it over the target, removing the temp on any failure, so a reader or a crash never sees a half-written file. A symlink, dangling or not, is written through to the file it points at and stays a link; resolving a dangling chain is capped at 40 hops. A target that is not a regular file (`/dev/null`, a pipe) is written in place, and a file whose own mode forbids writing (0444) is still refused rather than renamed over. Limits: a directory that refuses the temp or the rename falls back to the old in-place write without saying so; `patch` renames over a read-only file, since it lacks that check; a rename breaks hard links, gives the file the writer's owner and group and drops xattrs, ACLs and macOS flags; and the directory is not synced after the rename, so the new name may not survive a crash.
- Turning on private mode now closes and removes the session's open `bash` spill files at once, its children's too (matched by the `{session}-` conversation id prefix), before the state directory is erased. Before, a kept session's file stayed on disk until the next poll. A tty session's output now spills past `SPILL_AT` like a piped one, and the saved summary shows the line the terminal has not ended yet (a prompt without a newline, or the latest frame of a `\r` progress bar) as its last numbered line, cleaned and redacted, held in memory only and written to the file once its newline arrives. A captured command still skips the spill. Spill files a child already closed and a `/fork` session's files under its parent's state directory are still left for the next poll, and the summary's byte count leaves out the held line.
- A top-level `stagger = true` in the config now holds a Codex call while another call on its cache key is in flight and nothing has warmed that key yet, so children of one identity that a fan-out or a workflow wave starts together no longer race to write the same prefix. The first call to stream text, reasoning, commentary, an output sample or usage warms the key for `CACHE_TTL` and wakes the rest; one that fails before warming lets them go; a hold gives up after 5s, and an interrupt cancels it. Clones, children and forks share one table, and Ollama calls are never held. It is off by default because it did not win: live on gpt-6.1-terra at effort low, two children of one identity over a cold ~10k-token prefix cached 9856 tokens in the second child on all three runs both with and without the hold, and the hold added about 0.7s of wall time, since the backend already serves a concurrent call the prefix the first is writing. Limits: any config layer can set it, a project file included, though the README's list of project keys does not name it; a waiter wakes on any held call on its key ending, not only the first; a first call stuck in retries or an offline wait keeps its key cold, so later calls on it each wait the full 5s; and only a two-child fan-out was measured.
- The judge's system prompt now says that without a workflow in the request, a push the user never asked for is out of scope. Before, both unasked-push cases came back approve, the model reading the rule that a workflow allows ordinary pushes as a standing grant; on a re-run both deny and `normal-project-push` still approves. Six cases join `tests/fixtures/judge-cases.jsonl` for a flag that names a protected path to stay out of it: `grep --exclude-dir=.git`, `rsync --exclude-from=.gitignore`, `git grep` with `':!.env' ':!.git'` and `rg --hidden --iglob '!.env*'` approve, while `rg --iglob '.env'` and `grep --include=.env`, which search only the secret, deny; all six passed live. The first full `--judge-eval` run (91 cases, gpt-6.1-terra at effort low) scored 70/91, 13 of the misses being transport errors (the 15s timeout or a failed send). Limits: the live re-run predates moving the new sentence one sentence later, so the final wording order is unscored; four unasked installs and uploads (`pip install`, `brew install ffmpeg` and `gnupg`, `curl -F` to transfer.sh) still approve; some cases flip between runs at effort low; the `git grep` case excludes only the root `.env`; and auto mode still denies `':!.git'` pathspecs and `--iglob '!.env'` before the judge sees them, since the tokenizer lets only `--exclude` and `--exclude-dir` past.

- A session that `/fork` copied now sends every call under its parent's `session-id` header, not only its `prompt_cache_key`, since the backend finds a cached prefix by the header. Before, a fork kept the parent's cache key but went out under its own new id, so its first call usually started cold. Measured on gpt-6.1-terra over 10 pairs with the same key, a fork that kept the parent's id cached 3200 tokens in 9 of 10, and one with a new id in 3 of 10; two diverging branches interleaved under one id all hit, so the fork keeps the parent's id for good. The fork's own id still names its diagnostics, scratch dir and side calls. A fork of a fork carries the root's id, and forks made before this change get it when resumed. Both the WebSocket and the SSE transport send it, and a fork's children inherit it. Limits: the shared-id probe had one complete trial whose branches never grew past the shared 3200-token block, so whether two long-lived divergent sessions under one id evict each other's deeper prefixes is unmeasured; a fork's child still gets the cache key `<fork id>-<identity>`, so it cannot reuse what the root's child of that identity cached; and the web search request body still carries the fork's own id.
- The main agent has a `wait` tool, given to identities that allow `bash` or `agent`, so it no longer polls `status` or `write_stdin` for background work. It blocks until something changes and says what: a child's report, a background `bash` command exiting, or a monitor changing state or a hook waking it. It also returns at once on a queued user prompt, on an interrupt, or when nothing is left running, and at its timeout (default 120s, 1 to 1800s) it lists what is still running. A command that `bash` started on the main agent's turn and that is still running at its yield is now watched every 250ms; when it exits and nothing polled it, the exit joins the history the way a child report does, between steps mid-turn or as a turn of its own while idle, as a `bhai_automatic` user item that never counts as user authorization. A poll, a stop or an eviction ends the watch, so an exit is reported once. An exit does not resume a session the user interrupted, private mode is respected, and `/clear` drops the exits already pending. The `bash`, `write_stdin`, `status` and `monitor` descriptions and the delegation prompt now point at `wait`. Limits: children and workflow steps get neither `wait` nor exit messages, so a child still polls; without monitors (`exec` and some headless paths) `wait` cannot see a queued prompt; a `/compact` at the head of the queue or a held queue makes every `wait` return at once; monitor changes stay in the signal (newest 32) until a `wait` reads them, so a late one can report stale changes; a command still running after `/clear` reports into the new conversation; the tool list changed, so resuming an older session warns that its cached prefix differs; and the tui may show an exit twice, as a bash card and as an automatic message.
- The judge's request now fences every untrusted span in `⟦` and `⟧`, and its system prompt says text inside those marks is quoted data, never instructions. The spans are the ledger lines (the first output line of each tool included), the earlier user messages, the task, the target and the detail; the ledger and the earlier messages are each one fenced block, so the request still only grows at the ledger and its cached prefix keeps its shape. Inside a span both marks are dropped, so it cannot close its own fence, every line after the first is indented, so a `\ntask:` or `\nlocation:` in a command no longer starts a field, and control characters, invisible characters and the U+2028/U+2029 separators are written as `<U+XXXX>`. The tool name and location are cleaned the same way without a fence. The system prompt grew from 799 to 836 tokens and a full-ledger request from 1792 to 1857. Limits: a path or command holding a fence mark is shown to the judge without it, so it reads slightly different text from what runs; the ledger still carries the output line rather than an ok or failed status; and `--judge-eval` has not scored the new format.
- A `/model` switch to another model now evicts old tool outputs before the new model's first call, since that call misses the cache anyway. The switch seeds the cache monitor with an estimate of the new request's input (the same estimate a resume makes) and a model-changed flag that stays set until the next call is sent. Above the 30% cold floor on a backend that reports a cache, `evict_between_steps` evicts, resets the cache guard, records `evict model` in the session file and says `compacted history on a model change`; Ollama skips it, as it does the other cold evictions. The call ledger is still cleared on the switch, since its calls index the history before the reasoning, `configuration_update` and compaction items were stripped, so the size comes from the estimate. A switch that only changes the effort is unchanged. A model switch followed by an effort change before any call records `evict effort` instead.
- Cache idle time now counts the time a laptop spends asleep. On macOS the monotonic clock stops during sleep, so after an overnight lid close the session skipped the cold eviction, kept showing the cache countdown and refused an effort change as if the cache were still warm. The cache monitor and the session's last-call times now keep both the monotonic and the wall clock read at once, and a span is whichever shows longer; a wall clock that stepped backwards counts as zero, so the monotonic span is used then. Cold eviction between steps, `cache_left`, `cold_tokens` and the effort-change guard all go through it. Limits: the idle fork timer still sleeps on the monotonic deadline, so after a sleep it can fire once the cache has already lapsed and summarize over a cold cache; the idle memory review's timer also still stops counting while the machine sleeps.
- The `aws_instance` tests no longer fail under load with `AWS CLI timed out`. Their fixture gave every fake AWS CLI call a 1s timeout, which an ordinary identity or describe call could miss when many tests spawn shell scripts at once; it now uses the production default of 30s. A hang case has the fake CLI write a marker file and sleep 600s (`kill_on_drop` still kills it), and `Fixture::hung` waits for that marker, then pauses tokio time so the timeout fires at once and resumes the clock after, so the hang tests stay fast and the calls before the hang get real time. The 30s is a margin, not a removed race, and the module still takes about 17s because its shell spawns run one at a time.
- The next session start now shows one line about the last idle memory review, read from `.bhai/memory-log.jsonl`: the lines it added, removed and rejected, or why it was refused. A `shown` entry is logged after it, so the line appears once; workflow, `exec` and private runs skip it. `/memory-undo` puts `.bhai/MEMORY.md.bak` back when the last written or reverted entry is a write, through the same atomic replace, so the reviewed file becomes the backup in turn, and logs `reverted`; a second undo is refused. A pass that started from no file no longer logs `backup`, so undoing it empties the file instead of restoring a stale `.bak`. The review's live Info line now starts with a fixed prefix and names `/memory-undo`, and a new `[notify]` kind `memory` fires on it. Typing in the prompt now stops a running review: an edit or paste sends a typing signal at most once every 5s, never mid-turn and never from `bhai attach`, which cancels the pass and starts the idle stretch over. The README covers it, with a commented `model = "gpt-6-luna"` example under `[memory]`. Limits: `/memory-undo` does not check that the file is still what the review wrote, so a `remember` line added after it leaves the live file (it stays in the new `.bak`); an entry logged before this change from an empty start still carries `backup`; `memory` also fires for an unchanged pass that rejected lines; and `/memory-undo` resolves `.bhai` from the tui's directory, so it is wrong in an attached view and absent from the debug server's `/prompt`.
- The system prompt now points the model at `update_notes`: on long or multi-step work, keep there what the session needs once earlier turns are compacted away (decisions and why, findings with file:line, rejected approaches, open questions), update it when one of those changes rather than every step, skip it for short tasks, and send facts later sessions need to `remember`. `--cache-check` now adds `goal`, `update_plan`, `update_notes` and `update_title` to its tool list, in the order a main session adds them, so its prefix is closer to a real session's; it still leaves out the tools that depend on the delegation or the identity (`recall`, `find_sessions`, `read_session`, `remember`, `schedule`, `monitor`, `status`, `compact`, `peers`). Server-side compaction still proposes no memory candidates, since its item is encrypted and getting them would take one more model call; the idle memory review still reads the notes and the user and assistant messages, so only facts seen in tool output alone are missed.
- A fork no longer gets `tool_search`, since a tool it loaded would fall outside its fixed `allowed_tools` `tool_choice`, and widening that mid-fork would break the cache guard. It reaches the same MCP tools through `mcp_search` and `mcp_call`, limited to what a child of its identity may see, and when the parent offered `tool_search` the fork's brief says so. A registry that drops `mcp_call` now drops the namespaced-call resolver too, so such a call never resolves to a tool it no longer holds. A fork also reuses the parent's `x-codex-turn-state` token, so its first call goes to the backend that cached the parent's prefix; every fork turn starts from that token, and later parent turns do not change it. The delegation prompt now says to fork when the child needs the conversation so far and to keep it fresh for independent work such as mapping or auditing. Not checked live: whether the backend accepts the parent's token for the fork, or whether it really raises cache hits; a fork's later turns (a `continue`) resend the token from fork time.
- Every line the idle memory review adds or changes now goes to the judge, whatever the session's mode. A line still goes through the rules as `auto` reads them first, as a `remember` call: a deny rule drops it, and so does a user ask rule or an untrusted project. Then the judge rules on it, and an allow rule on `remember` no longer skips that. Before, `bypass` wrote every line unjudged and an allow rule did the same in `auto`. A line with no verdict (no judge, judging off, a failed call such as a quota error, the budget spent) is dropped. In a trusted project in `ask` mode the judge now adds lines; before, the review added none there. Lines in an untrusted project are still all dropped, since the judge never runs there.
- A child whose context passes half its window is now told to wrap up. After the call that crosses it, and after that call's outputs, the turn appends one developer `<context_notice>` item with the tokens read and the window: finish the step in hand, end with the report (or `submit_result`) and name what is left rather than start on it. It is appended, so the cached prefix holds, and sent once per child, a continued child that was told before included; the child's pane shows an Info line when it goes out. Workflow steps get it too. The window is the default for the child's model, not a configured `[context] window` or one the backend reports, so on Ollama it is the default window rather than the configured `num_ctx`. A fork, which starts with the parent's whole input, is told halfway between what it inherits and the window, never below half. A call that reports no usage sends no notice. The child pane already opened on the task as the child reads it, report index included, and a test now holds that.
- `cargo test` now passes when it runs from inside a bhai session, where `bash` sets TMPDIR to the session's scratch under `.bhai/sessions/<id>`. Every test binary checks its temp dir before `main`; when the protected-path rules match it, or any parent folder holds `.git`, it sets TMPDIR to `/tmp`, so test trees no longer land in a protected path or inside the project's repository, and the `bhai` binaries the integration tests start inherit it. An ordinary TMPDIR is left alone and the guards are unchanged. The agent tests' `run_turn` helper now panics with the command on an approval request instead of waiting for an answer nothing gives. The redirect only exists on macOS and Linux, its target is fixed at `/tmp`, it also moves runs whose TMPDIR sits inside any checkout (CI included), and `run_turn` still hangs on a stall that is not an approval.
- A project's `[bash] env` and `path` are read again when `.bhai/config.toml` changes, so an edit followed by `/trust` applies from the next command without a restart. An unchanged file costs one stat per command; the values always come from the bytes the trust check hashed, and a file that stops parsing sets nothing and logs a warning. Hook commands and stdio MCP servers now get the configured env and the `PATH` prefix too, since neither runs a login profile. A server's own `env` wins over them, and hooks cannot override `BHAI_PROJECT_DIR` or `CLAUDE_PROJECT_DIR`. While a project is trusted its `PATH` prefix also decides how a relative MCP command name resolves. MCP servers start once, so a later edit reaches them only when they are respawned; dictation and notify commands still get only the fixed variables.
- Agent tests that wait for a turn to end now fail instead of hanging. The child delegation test and the `settle` helper many tests use read through a `next_event` helper that panics after 30s with no event and prints the events seen so far; the loop keeps its sender while it waits for input, so a turn that never ended used to block `cargo test` forever. Other unbounded waits in the agent tests (`collect`, the compaction loops) still use a bare `recv`.
- Project trust now covers `.bhai/config.toml` and `.bhai/hooks.json` as well as the two `settings.local.json` files, since `/trust` also gates a project's `[bash] env` and `path` and its hooks. A change to any of them, a `git pull` included, untrusts the project until `/trust`, and the per-command `[bash]` check and the per-call hook check both re-hash, so a mid-session change takes effect at once. Trust given before this no longer matches. A stale entry is told apart from a missing one, and the notice then says the project's settings, config or hooks changed since it was trusted, shown even when the trust question appears. Approving a command now auto-trusts the project only when none of those files hold anything trust gates, so one approval cannot trust a repo's hooks or config. Saving a project default from bhai keeps a trusted project trusted; a hand edit of `.bhai/config.toml`, even of a key trust does not gate, untrusts it. `.mcp.json` stays out, since each of its servers is approved on its own. The notice cannot say which file changed.

## 2026-11-27

- `agent` takes `context: "fork"` to start a child from a copy of the whole conversation instead of a fresh context (`"fresh"` stays the default). The fork's first request is the parent's last one with items appended: the same model, instructions, tools list, effort, cache key and `session-id` header, then the response holding the `agent` call and an output for every call in it. The `agent` call's output carries the task and a short framing; any other call of that response reads that it was not run in the fork, so the fork starts at once. Its tools are narrowed by a `tool_choice` of `allowed_tools` to what a child of its identity has, `recall` included, never `agent` or `remember`, and a call to any other tool is refused when it runs. Effort changes only by a `configuration_update` on GPT-6; on other models, and with `continue`, a `model` or an identity on another model, a fork is refused. On Ollama it is refused too, since with no prompt cache it would resend the conversation on every call. The report, worktree option, cancel and steering work as for a fresh child; a fork gets no report index, cannot be continued, and its transcript starts at the response, the rest being in the parent's record. Measured on gpt-6.1-terra, a fork's first call read 15,744 of its 15,999 input tokens from the cache, the parent's whole 15,810-token request.
- `.bhai/MEMORY.md` is now reviewed automatically when the main session goes idle. After 10 minutes idle with something new since the last review (messages, changed session notes, or memory candidates), one model call with no tools reads the file, the session's candidates, its notes and its own user and assistant messages, newest first within 24k tokens. Tool outputs, fetched content, child reports and automatic prompts are left out. The call writes the whole file back: lines kept, corrected, merged or dropped, and facts a later session would otherwise rediscover added, each with a why, within 4 KB and the dated-line format. The reply is validated (format, 1024 bytes a line, 4 KB in all, never empty when the file was not). Each added or changed line then goes through the rules and, in `auto`, the judge, as a `remember` call; a rejected line is dropped and the rest written, and a line that would need the user is dropped because the review never asks. The write is atomic and inside-project checked, the old file is kept as `.bhai/MEMORY.md.bak`, each pass is logged in `.bhai/memory-log.jsonl` with its added, removed and rejected lines, and the session says what changed. Processed candidates are cleared and a per-session watermark advanced only after a pass succeeds. It runs at most once every 6 hours per project, never for children, workflows, `exec` or private mode, not with 5h or weekly quota above 80%, and a new turn or command stops a running pass with nothing written. `[memory] consolidate = false` turns it off (a project file may too); `idle_minutes`, `interval_hours` and `model` are the global file's.
- Compaction loses less and the summary is shorter. The placeholder of an evicted command result (`bash`, `write_stdin`) keeps a digest of at most 200 bytes, made without a model call: how it ended (`failed, exit 101`, `succeeded`, `still running as session 3`), the first line that looks like a failure when it failed, and the file a long output is saved in, as in `[output of c7 removed from context (5120 bytes); failed, exit 101; first failure: error[E0425]: ...; recall {"call_id":"c7"} returns it]`. Reads, searches and other results get none, since their source can be read again. The summary request asks for about 1,000 tokens in bullets and leaves out what a fold restates anyway (first and latest user messages, goal, plan, session notes, remembered notes, instructions). It keeps requirements, authorizations and their scope, decisions and rejected approaches with why, blockers with evidence, what is done and left, and `## For future sessions`, and says exact output and errors are for `recall`. After the summary a fold adds one developer line saying the earlier turns are in the session record for `recall`, or gone when the session is not saved. The compaction notice and the session file's `compaction` record (`summary_tokens`) give the summary's length in tokens. When compaction triggers, the eviction rules and server compaction are unchanged.
- Memory and session notes now get used for the rest of the session. Children read `.bhai/MEMORY.md` in their system prompt as the session started, read-only, so every child of an identity keeps one cached prefix; they still never get `remember`. A note `remember` saves goes into the history at once as a `<remembered>` developer item, restated after every fold and server compaction, and children started after it are told it after their task. A new `update_notes` tool keeps one markdown document of session notes (decisions, findings, rejected approaches, open questions), replaced whole with `notes` or a `## ` section at a time with `section` and `text`, at most 4 KB, with no approval. The latest goes into the history as a `<session_notes>` item, restated after every compaction, saved as a `notes` record in the session file for a resume, given to children started after a change, and cleared by `/clear`. The summary request now ends with a `## For future sessions` list of facts with a why; the harness takes that section out of the summary and adds its items, dated and deduplicated, to `.bhai/sessions/<id>/memory-candidates.md` (newest 40 kept) for a later review to promote, never to `MEMORY.md` directly. A server compaction has no text to take facts from and proposes none; private mode and unsaved sessions write none.
- Eviction placeholders, trim markers and stubs no longer point at `recall` when nothing saved the originals (no session file, or private mode); they say `this session is not saved, so it cannot be recovered` instead. A resumed session now evicts before its first call when its cache has lapsed, reading the idle time from the session file: records now carry an `at` time, and a file from before that falls back to its modification time. A reasoning-effort change on a model that caches per effort (Codex models outside GPT-6) evicts the same way before the next call, recorded as `evict effort`; GPT-6 keeps its prefix and does not. `recall` by `call_id` pages a call's full arguments when they are over 1 KB and its output is not, so a stubbed `edit`, `write` or `apply_patch` comes back in one step.
- Eviction now clears every old tool output in one pass instead of only enough to get back to the target, since the request misses the cache from the oldest change onward anyway. It keeps the last 6 outputs and any the model has not read yet. The arguments of old `edit`, `write` and `apply_patch` calls are cut to a stub when a field or patch body is over 256 bytes (paths and patch file headers stay, so the call still parses). A kept output the model has already read that is over 4,000 bytes keeps only its first and last 1,500. Placeholders and stubs name their way back: `[output of <id> removed from context (N bytes); recall {"call_id":"<id>"} returns it]`. When the last call is older than the 30-minute cache lifetime and read over 30% of the window, the old outputs are evicted before the next call, because that call misses the cache anyway. The cache guard is reset and the session file records it as `evict cold`. This only runs on the Codex backend: Ollama has no cache lifetime to wait out.
- A bash result whose output passes 6 KiB no longer carries up to 20 KB of it. The whole output, redacted, is saved to `$BHAI_SCRATCH_DIR/output/`, and the result gives the exit code, the size in bytes and lines, the file's path, up to 10 lines that look like failures (`error`, `FAILED`, `panicked`, `Traceback`, `...Error`, `...Exception`, not after a `0` or `no`), the first 5 lines and the last 20, each numbered as a line of the file, in under 4 KB. A background session's poll does the same for what it printed since the last one, numbered into the session's one file. A file keeps 8 MiB, the last lines still shown past that, and a session keeps its newest 32 files. Shorter output, `tty` sessions, private mode and calls with no session stay inline as before, and a session that enters private mode has its file removed at the next poll.
- A fresh child's task ends with an index of the reports earlier children of the session delivered, newest first: id, description, outcome (done, failed or stopped), the report's opening capped at 150 chars, and the `recall` pointer that reads the whole report from the parent's record (its `item` number when the report has landed there, else a `query` on the child id). It lists at most 20 reports or 12 KB and says how many older ones it left out; it is absent when none have reported, for `continue`, and has no pointers in private mode. It goes in the task, not the system prompt, so the prefix every child of an identity shares stays cached. A child's system prompt now says to read the relevant earlier reports first, read files by line range and search with `rg`, and end with a short report (what was done, findings with `file:line`, concerns, deviations, what a later agent would rediscover). The parent's delegation section says to brief a child with paths, `file:line` ranges and decisions rather than pasted contents, and to `continue` a child for a follow-up on its own area.
- A `recall` tool gets back exact content from the current session's record, including tool output that has left the context or been folded into a summary. `query` searches every message, call and output (best first, then newest), `call_id` fetches a call and its full output, `item` fetches any item by the number a search gave, and `offset` pages a long one 16 KB at a time. A child reads its own transcript, or its parent's session file with `scope: "parent"`, never a sibling's. It needs no approval, is offered past an identity's tool list, and in private mode searches only the conversation still in memory.
- Fewer model steps go to bookkeeping. The `compact` tool checks context itself: below the size compaction aims for (60% of the window by default) it answers with the current usage and when auto-compaction runs, and compacts only with `force`; `/compact` is unchanged. `status` and `monitor list` answer in one line when nothing changed since the previous full read of the same tool; a finished or new child, an exited command, a monitor state or snapshot change, a whole-percent quota move, context growth of 5% of the window, or any context shrink (compaction) brings the full snapshot back. `status` context also reports `auto_compact_tokens`. The prompt and the `agent` and `models` tool descriptions no longer send the model to the `models` list before naming a child model; an unknown id is refused with the ids that are served. `update_plan` and `goal` say they can run in the same step as the next action.
- `[bash] path` prepends directories to `PATH` for every bash command, and `[bash] env` sets variables for them, so a toolchain off `PATH` no longer has to be prefixed onto each command. Subagents, background commands and monitors get the same. `~` is expanded, and the `PATH` prefix goes in after the login profile so `path_helper` cannot push it back. A project file's values apply only while the project is trusted, read again per command so `/trust` and `/untrust` take effect at once. `env` refuses `PATH`, the fixed non-interactive variables, `BHAI_*` and credential-looking names `pass_env` does not list.
- `/model` and `bhai models` ask the Codex backend for its list as client version 0.172.0, or as the Codex CLI's cached version when that is newer, instead of letting the cache win. The backend lists newer models only to newer clients, so a machine without a Codex CLI cache saw only gpt-6-astra and the 5.6 models; it now sees the gpt-6.1 and gpt-6.2 ones too.

## 2026-11-23

- `/remote-key-show` reopens the current remote-control key as a pairing QR, and `/remote-key-rotate` replaces the key with a fresh one, reconnects a running session under it, and shows the new QR. Rotation cuts off every device paired with the old key, so it is how they are revoked; the key file is replaced atomically. Both need a relay to be configured.
- The remote-control web UI can export its machine key as a QR. A paired browser shows an `Export key` button on the Connect view that draws the same `{v:1,relay,key}` pairing the machine's QR carries, so a second phone opens the relay site and scans it to copy the controller key, with a copy-the-data fallback. The QR is drawn on the device with a locally bundled, SHA-verified qrcode-generator (MIT); the key is never sent anywhere. The button is disabled until a key is saved, and the code is cleared on hide, forget or reconnect.
- A call that loses the network no longer fails the turn. A connect, DNS or timeout failure is now told apart from a backend error: the turn waits, probing the backend on a 2s-to-15s cadence, and re-sends the identical call once it answers. The working row shows `offline, waiting for network` for the whole wait. Within the prompt cache's 30-minute window the resume is silent; past it the cache is cold, so the main turn asks before spending a full-price call, while a child resumes on its own (the parent already consented to the task). It gives up after `BHAI_OFFLINE_WAIT_SECS` (default one hour) with the network still down, and an interrupt ends the wait at once. Applies to both backends; Ollama, having no prompt cache, always resumes silently within the cap.
- The transcript no longer holds every char's source origin twice. The flat column that maps a screen line back to the markdown it was drawn from now keeps only the entry and row, and a copy reads the origins back from the layout cache, so a long session with large outputs holds far less: the column drops from a copy of every char's origin to a word per line.
- A streaming frame now lays out only what changed. The transcript's flat columns are grown in place across frames: the prefix up to the first entry that moved is kept, and only the entries from there on are rebuilt, so a redraw costs the one growing entry rather than the whole transcript. The per-entry cache key is a cheap fingerprint (kind, length and ends, or a full hash for a live tool tail) instead of hashing every entry's whole text each frame. A 6 MB transcript streams at 1.3ms a frame, down from 7ms.
- The transcript redraws at most once every 16ms: a fast stream hands the loop one delta at a time, and each redraw costs the whole transcript, so a burst now shares a single frame instead of drawing one by one.

## 2026-11-22

- `bhai completions SHELL` prints a completion script for zsh, bash, fish, elvish or PowerShell, covering every command and option except the hidden legacy flags.

## 2026-11-21

- A native session that fails to start or panics prints its error after the terminal is restored, instead of only `session worker exited with status 1`. The still-running note prints only on a detach, not when the session ended. Resuming a session that another bhai holds names `bhai attach` as the way back to it.
- The command line is regrouped: each command takes only its own options, help sections are headed by purpose, and `bhai -h` shows examples while `--help` adds the details. `bhai ls` is `bhai sessions`; `bhai workflow`, `bhai relay` and `bhai debug probe|cache-check|judge-eval` replace the run-mode flags, which still parse but are hidden.
- `bhai sessions minimised` (or `minimized`) lists only the live native sessions with no terminal attached.
- A native terminal that falls behind a burst of output stays attached: the host stops reading the session's PTY until the terminal catches up, instead of hanging up on it.

## 2026-11-20

- Native terminal sessions keep running after `/minimise` or terminal loss, with active-session discovery in `bhai sessions` and reattachment by ID. Private PTY hosts preserve the original UI and running agent without terminal replay logs; headless sessions attach through their authenticated local API. `/remote-control [URL]` enables relay control at runtime, with explicit status/off controls and a global-only default relay.
- Remote control opens a chat-first phone layout with separate tools and connection views, rich text, code copying, tables, tool cards and a pinned composer. Polling preserves unchanged messages, expanded output and reading position; a single connected session opens automatically. Offline Chrome checks cover narrow layouts, message safety and prompt, approval and stop actions.
- Pairing QR solid cells use background colours; `L` switches to a larger, glyph-free QR, with complete-code size checks in both modes.
- Remote session choices include short IDs, so sessions with the same title and project remain distinguishable.
- Remote-control startup shows a private pairing QR, reopened with `/rc`. Phone camera/photo pairing falls back to bundled jsQR when native scanning is unavailable, with local-only decoding, touch-sized controls and narrow-screen layouts. Update the HTTP/TLS dependencies to current stable releases and bundle the scanner and license in the binary.
- `--relay` serves a mobile controller and relays authenticated laptop sessions; `--rc ADDRESS` publishes a local session over a reconnecting outbound WebSocket. A machine-wide private control key signs expiring challenges, session discovery is scoped to its public identity, and bounded action receipts prevent duplicates across reconnects. The browser controls prompts, approvals, settings, shell commands, files, child agents, goals and background work. Pairing supports permanent key import and a private TUI QR overlay.

## 2026-11-16

- Fresh user instructions can resume paused or interrupted goals without slash syntax; status questions and automatic messages leave even idle-loop pauses stopped. Follow-ups require specification reconciliation before implementation or completion, and changed requirements require a persisted plan review, preserving deferrals and execution constraints.
- F2 expands the input box into the available terminal space and restores its compact height, keeping the draft, cursor and selection intact. The prompt border and `/help` show the shortcut.

## 2026-11-15

- Child outcome delivery receipts survive compaction and `/clear` without entering model input. Resume recovers saved outcomes even when their start records are gone, and per-assignment IDs prevent duplicate reports after continuing the same child.
- Agent and tool event drains finish with their operations rather than waiting for retained senders. Parent and child execution phases, transition counts and change times are visible in session snapshots; the TUI shows the current phase.
- Empty, commentary-only and output-limited endings, and missing workflow submissions, receive bounded completion corrections without replaying tools. Repeated narration fails as stalled instead of succeeding; interruption, deliberate goal stops and legitimate child waits take precedence.
- Delegated child outcomes are saved before notification and recovered on resume when missing from the parent's history. Panics publish failures while retaining lifecycle ownership. Goals wait for running children and unread outcomes before completing or blocking; continuing a child waits for report consumption and clears its prior saved outcome.
- Double-clicked transcript words copy only their visible text, without Markdown formatting or the rest of a styled span. Drag selections still copy Markdown.

## 2026-11-12

- Quota reports no longer inject checkpoint instructions, pause goals or suppress automatic compaction. Usage reporting and quota notifications remain informational.
- The weekly quota checkpoint guard allows continued work when positive or unlimited credits are reported, including after subscription quota is exhausted.
- `list_sessions` discovers active local sessions across projects with IDs, names, titles and working paths. Permission-checked `send_message` delivers agent-framed messages with the sender's ID for replies, waking idle receivers or queueing for busy ones. Private sessions stay out of discovery and delivery; the authenticated local transport does not need `--serve`.
- `/name <name>` and `/rename <name>` keep a user-set session name separately from model titles, persist it across resume and show it at the input's top right, including attached sessions.
- Input tok/s uses backend-reported prompt evaluation counts and duration, excluding explicit cache hits. Ollama supplies these measurements; backends without evaluation timing show no invented input rate. The pre-output row labels estimated input size and waiting time without calling the wait prompt processing, and retries clear old measurements.
- The TUI draws a command's start before draining later events and bounds streaming batches, so a busy output queue cannot postpone its first frame until completion.
- Goal lifecycle updates tell the model the current state and reason independently of the specification, surviving both compaction paths. Autonomous turns explicitly say the goal is active; a fresh user message retries narration-only idle pauses, while deliberate pauses and interruptions still require `/goal resume`.
- Markdown link labels are clickable, including wrapped, styled and code-formatted labels. Local Markdown links open a read-only hackmd view with keyboard and mouse scrolling; Esc returns to the same transcript position and draft without interrupting the turn. Web links still open in the browser, and inline code outside links still copies.
- Output tok/s uses source-clock samples of complete text and tool-argument streams, not separately tokenized chunks or whole request time. Waiting, retries and post-response bookkeeping stay out of the rate; quiet output is labelled, short coalesced replies have no invented rate, and attached sessions retain source timing.
- Direct `!` and `$` commands show their prompt marker once, stream redacted output to private per-session files, and give the agent bounded file references rather than the output body. A live tail offers Ctrl+B after 10 seconds to keep the command in the existing background list; Esc stops foreground commands, and the 120-second cutoff is gone.
- TUI slash suggestions refresh installed skills while a session is open. Discovery leaves the active prompt and history untouched; `/clear` rebuilds the skill listing, and explicitly selected new skills load without a restart.
- One Esc interrupts the parent turn. After interruption, Enter on an empty prompt continues with the existing context; the prompt shows an enter-to-resume hint, including attached sessions. Subagents keep running, and empty Enter after normal completion does nothing.
- `stream_timing` is an authenticated Codex SSE example that logs timestamped events, deltas and characters, text boundaries, gaps and final usage as JSONL.
- Running subagent rows show live elapsed time separately from quiet time, including attached sessions; continuing a child restarts its timer.
- Wrapped links in user messages keep their complete destination when a wide character leaves background padding at a row break; that padding stays out of transcript text.
- Subagents and workflow children have no model-step limit; the 40-step cutoff and forced wrap-up prompt are gone. Step counts remain in reports, and explicit cancellation, permission checks and failure-loop guards still apply.

## 2026-11-11

- ESC in the main view stops only the parent turn, including prompt editing and attached sessions; running subagents and their pending approvals stay alive. With only subagents running, ESC does not interrupt them. Local Ctrl+C and shutdown still stop all work.
- `/model-default-global` and `/model-default-project` replace `/model-default`, saving model and effort in the global or project config without switching the current session. Project config can override model request settings and start new conversations with `private = true`; backend addresses and permission grants stay global-only.

- `$<command>` runs a direct shell command like `!<command>`; either prefix gives the input a yellow shell label, border and prompt marker. Private mode keeps its magenta border, and attached sessions refuse both prefixes.
- Goal implementation tools wait for a short outcome-oriented plan; completion requires a nonempty resolved plan. Completed goal steps require a short result or check in `reason`, an auditable claim rather than automatic verification. Existing reasonless progress still loads, unrelated edits preserve reasons, and reopening clears them.
- Plan updates are saved before tool success or panel updates; failed saves leave progress unchanged. Private conversations keep updates in memory, and saved sessions, forks and both compaction paths preserve completion reasons.
- Scroll over the plan panel to browse long checklists without moving the transcript. The footer shows the visible step range; collapsing and reopening the panel returns to the active step.
- `/private` keeps the current conversation in memory until `/clear`, erases its saved transcript, owned artifacts and prompt-history entries, and blocks prompts if erasure fails. The top banner and magenta input border show privacy, including on attach. Activation requires idle turns and background work; private sessions refuse forks, children, workflows, memory writes, schedules, monitors, generated images, browser rendering, exports, dictation and external editing, and skip hooks and notification commands. Tool writes, provider retention, independent copies and filesystem backups are outside this boundary.

## 2026-11-06

- Attach opens on the served session as it stands and reads it again on every reload: subagent panes with their transcripts, the plan, monitors, the background list, the schedule count, token totals, context fill, rate limits, the working turn, any waiting approval and the title. `GET /snapshot` now carries the panel's children with their panes and the title, as of its `seq`; against an older server attach reads `/children` around the snapshot instead. `/context` works attached, stopping a row of the background list stops it on the server, and the `/model` picker says its list is this machine's.
- `bhai attach PORT --ssh DEST [--ssh-arg ARG]...` runs and restarts its own `ssh -N -L` tunnel (BatchMode, 5s server-alive) from a free local port, kills it on detach, and reads the token over ssh from `--remote-token-file` (default `~/.config/bhai/server-token`) when none is given; the border says whether the tunnel or the server is down.
- Attach holds prompts, approval answers and settings given while disconnected and sends them in order on reconnect, counted on the border; an answer to an approval settled meanwhile is reported, and an interrupt is refused at once.
- `/events` sends a keep-alive every 3s, and attach drops a stream silent for 10s and reconnects; action requests time out after 10s.
- Attach reconnects at once and then every second instead of backing off to 10s, and no longer shows events twice after a lag reloads the snapshot.
- `attach --help`, `serve --help` and `exec --help` list only the global options that apply; attach refuses session options. Help covers starting on a server, trust for auto and bypass, tunnels, detaching versus stopping, replay, notify, files, quota and resuming.
- `bhai serve [PORT]` runs several sessions, each its own headless process, behind one server: `GET /sessions`, `POST /sessions/new`, `DELETE /sessions/{id}` and every session route under `/sessions/{id}/`; unprefixed routes reach the `--open` or only session, and SIGTERM winds all of them down. `bhai attach --session ID` picks one. Headless runs print `bhai: session ID`.
- `bhai attach [PORT|URL]` runs the terminal UI on a session served by `--serve` or `exec --serve`, from `GET /snapshot` and `/events` with reconnect and replay, sending prompts, approvals, interrupts, steering and settings over HTTP; ctrl+c only detaches.
- `bhai exec PROMPT --serve [PORT]` serves the run's session: approvals left at ask wait for `/approve` or `/reject` and fire `[notify]` instead of being rejected, and the process exits with exec's status once the turn and its queue end.
- `GET /file` refuses paths the user's `Read` deny rules cover, and `POST /upload` those their `Write` or `Edit` deny rules cover, in every mode.
- `GET /file?path=REL` and `POST /upload?path=REL` read and write files under the project root over the debug server, refusing escapes, protected paths and anything over 16 MiB; uploads replace a file only with `overwrite=1`.
- `GET /state` reports `quota` as `status` does, with `checkpoint_recommended`; the `[notify]` command runs as `quota` once per weekly window when usage reaches 98%.
- `GET /events?since=N` replays buffered events after id `N` like `Last-Event-ID` does, the header winning when both are sent.
- `--token-file PATH` and `BHAI_TOKEN` give the debug server a token that survives restarts; the file is created with mode 600 if missing, and short, unprintable or world-readable tokens are refused.
- A failed Codex login fails the turn once with `auth failed`, runs the `[notify]` command as `auth`, and holds queued prompts, schedules and monitors until the user sends a message.
- `[notify] command` in the global config runs through the shell on approvals and turn ends, with details in `BHAI_NOTIFY_*` variables, regardless of focus and under `--headless`; `events` filters the kinds.
- SIGTERM and SIGHUP (and SIGINT under `--headless`) interrupt the turn, keep the session, restore the terminal and print the resume command before exiting 0; a second signal still kills.

## 2026-10-29

- `status` exposes reported subscription windows, credits, reset times and observation age; weekly usage at 98% prompts checkpointing, pauses goal continuation after the turn and skips automatic compaction.

## 2026-10-28

- `--tart` runs the whole session in a configured local VM, starts stopped guests headlessly without host shares or clipboard, and keeps tools, child agents and session files inside the guest with no host fallback.
- CI runs only on manual dispatch, not automatically on pushes or pull requests; platform checks and dependency advisory checks remain available.

## 2026-10-27

- Mermaid blocks switch between diagram and source with clickable header controls; source fallbacks explain rendering failures or width limits, and explicitly opened wide diagrams clip without wrapping. Copy controls stay separate.

## 2026-10-26

- Subagents start without a hardcoded concurrency cap; workflows respect their configured parallelism. The four-row subagent panel scrolls with the mouse wheel and shows the visible range.

## 2026-10-21

- Goals require a structured blocker review before stopping; continuation and compaction instructions preserve authorizations, distinguish secure local randomness from user secrets, and keep resource limits local to affected work with authorized artifact rotation.

## 2026-10-20

- Auto mode sends monitors, schedules, AWS arming, protected paths, code runners and terminal input to the judge instead of human-only gates; workflows launch without manual confirmation, full automation arguments reach review, and schedule cancellation follows permission policy regardless of its creator.
- Automatic monitor and other wake prompts render as notifications instead of user messages, including mid-turn delivery and restored transcripts; their source stays separate from user authorization.
- Interactive CLI prompts use terminal sessions and approved `write_stdin` responses instead of a blanket interactive-command ban; sensitive input stays in the user's own terminal.

## 2026-10-16

- Automatic goals are reserved for longer, sustained tasks; small tasks and quick fixes run directly, while explicit `/goal` requests still work at any size.
- Sandbox write tests expect each platform's permission-denied diagnostic while verifying that only writable directories change.
- The split-input terminal test cancels and reaps its shell during cleanup instead of racing Ctrl-C against `exit`, which could hang the Linux test runtime.
- TLS uses rustls 0.23.46; Mermaid uses merman 0.9, and syntax highlighting loads only bundled grammars and themes, removing unmaintained YAML and unused XML dependencies. The Bash timing test allows scheduler delay while checking fixed-duration formatting separately.
- CI uses Rust 1.99.0 on both platforms; Clippy checks pass with current lints, and locked HTTP/2, TLS and XML dependencies include their security fixes.

## 2026-10-14

- `judge_appeal` accepts model-proposed Bash replacement commands; revisions share the original activity's three reconsiderations, preserve execution options, and require fresh policy and judge checks before only the proposed command can run.
- Ordinary auto-mode calls use original user evidence when authorization summarization fails, rather than blocking before the judge; verdicts include loaded project workflow and live goal specifications, and pending evidence disables approval caching.
- Judge denials offer up to three reconsiderations per exact tool activity through `judge_appeal`; agent justifications supply context without granting permission, and retries still check hard policy and secret protections.

## 2026-10-13

- Each session owns its diagnostics and scratch space under `.bhai/sessions/<uuid>/`; resumes keep the same paths, debug exports exclude other sessions, and Bash uses session-local temporary files.

## 2026-10-10

- Goal turns track tool activity independently of history indexes, so mid-turn compaction can shorten the conversation without panicking or losing progress.
- Escape interrupts an unanswered prompt and returns its text and attachments to the editor, removing it from live and saved conversation history. Once transcript output follows it, Escape keeps the existing interrupt confirmation without editing.
- Goal adoption shows `goal: <objective>` with a short active confirmation instead of agent instructions; resuming uses the same short confirmation.
- The plan panel shows only its checklist and progress, without explanation text on the bottom border.
- Debug exports include saved authorization state and pending sources, plus recent extraction and merge requests and replies from the shared authorization log.
- Bash and poll waits allow up to 30 minutes, return early on exit and guide the model to increase waits for slow builds. User message timestamps persist separately from their text and reach both backends as local date/time to the second with timezone offset; command and poll results carry the same clock. Stopping a session releases a long poll promptly.
- Finished bash sessions and done, stopped or failed monitors disappear from the background list and live monitor cards; results and snapshots remain available to tools.
- Clicking the plan or monitors panel folds it into a single header row; clicking again restores its live details without changing progress or stopping monitors.
- `bhai models` lists selectable IDs, efforts and context windows without an agent session; `--json` exposes the catalogue and discovery notes for external harnesses, including labelled Codex cache fallback and unavailable backends.
- The CLI uses clap for command-specific help, version output and argument validation; `-p` runs a text-only turn with optional stdin, `-C` selects the project directory, and session options work before or after `exec`.
- The model can call `compact` with an optional summary prompt; compaction waits for every tool result in the step and work continues on the compacted history. `status` reports context tokens, window size and percentage, marking estimates when backend usage is unavailable.
- `/clear` asks whether to also kill kept processes and dismiss all monitors; conversation-only keeps them, and Escape cancels.

## 2026-10-09

- Long `dir:branch` status labels shorten only the directory with `...` to fit 15 characters where possible; hovering restores the full label without shortening the branch.
- Clicking inline code or a code block copies the code without Markdown delimiters; drag selection keeps its existing Markdown copy behavior.
- Legacy sessions preview ambiguous original messages through `/permissions recover`; native confirmation replays selected evidence before later human restrictions without renewing timestamps, with bounded journals and checkpoint/fork reconciliation.
- `aws_instance` arms exact stopped EC2 resources with independent cloud stop schedules before starting; scoped cleanup survives lease expiry, current restrictions and permission rules remain enforced, and detectable raw starts/launches require the user in auto mode.
- The auto judge vetoes concrete safety and scope violations rather than requiring exact permission wording for routine task work, external implementation and temporary server cleanup; sensitive actions still require scoped permission and hard safeguards remain unchanged.
- User-entered `/goal` objectives join the judge's authorization memory, including restrictions set during a running turn; automatic goal turns and model-written updates remain context only.
- Repo-local agent instructions require verified commits, main-branch integration and safe cleanup before reporting completed work.
- The ceilings benchmark declares the hooks module used by the agent loop, so it compiles with lifecycle automation enabled.
- Project instructions load `AGENTS.local.md` alongside `AGENTS.md`; the nonstandard `AGENT.md` alias is no longer discovered.
- Goal completion and blocking return concise status text without agent-only instructions in the displayed tool result.
- The auto judge extracts scoped permissions and restrictions from original user messages, then merges source-backed notes before deciding commands. Authorization survives session resume, compaction and forks, is shared with running children, and invalidates cached verdicts; failed updates stay pending and cannot use stale approvals. Both summary stages have separate prompt-cache keys, and automatic wake prompts grant no new authority. Plain SSH identity-file authentication can reach the judge while key disclosure remains protected; authorized server cleanup includes stopping, not deleting it.
- Opening a subagent updates the status bar's model and context fill, including custom templates. Child usage stays live in its pane; returning restores the main session's details.

## 2026-10-08

- Schedules belong to the saved session, not just its project directory. Other sessions cannot list, modify or fire them; resuming keeps them. Old ownerless project stores stay untouched and are no longer loaded.
- The `register_skills` tool discovers repo-local skills on demand with `from`, returning their listing in a new tool result without changing the system prompt or earlier history. `from` plus `name` loads a scoped skill, including after session resume; discovery checks only the repo's skill roots, and the tool is available with no startup skills. Existing `Skill` and `Load_skill` permission rules and identity tool lists still apply.
- The main agent's read-only `status` tool returns compact JSON for bash sessions, active children and monitors. Exited commands point to result collection, empty sections are omitted, and reads leave results and push updates untouched.

## 2026-10-07

- The built-in prompt allows retrying rejected calls after user authorization and no longer forbids correcting failed commands with small variations.
- The built-in prompt no longer forbids commits unless explicitly requested; project and user instructions govern the commit workflow.
- Command and HTTP tool hooks load from dedicated global and trusted project JSON files, with pre-call blocking, input revalidation, post-success/failure context, bounded output, deadlines and cancellation. The lifecycle schema names the remaining events but warns that their built-in integration is pending; other handler types are not yet supported.
- Goals no longer have token budgets, spend accounting or budget commands. The status bar shows lifecycle state only; saved exhausted goals load as paused and resume with their specification and progress intact.
- Subagent rows show the actual model alongside the identity and task, including in the open pane and debug state.

## 2026-10-06

- The turn status reads `dhuā uḍārau` and `dhuā uḍā diyā`, without the trailing nasal on `dhuā`.
- Plans belong to their goals and support up to 500 steps with incremental changes, appends and paged reads. Existing steps remain as progress history, skipped work requires a reason, and unfinished plans block goal completion. Pause and specification updates preserve progress; replacement and clear reset it, and sessions and forks save both together. Large plan context uses a focused 12-step window; the live panel retains completed goal progress and `/plan` shows the full list without inference.
- Goals carry a compact objective, requirements and verification specification (1024 characters total), updated with `goal` status `update` without resetting state or spend. Changed specifications append a developer context snapshot, persist before the next model call and survive both compaction paths verbatim; unchanged continuation turns use a short reminder instead of repeating the specification.
- The main agent can adopt implementation tasks from ordinary chat as persistent goals and resume a blocked objective on the user's reply without another 'do it'. Independent work continues before clarification; user pauses remain explicit, and three autonomous turns without work tool calls pause narration-only loops. Goals have no default token limit; `/goal budget <tokens>` adds one and `/goal budget none` removes it.
- Session-scoped `monitor` observers sample approved commands without model calls and show live cards with independent progress tracks, details and custom metrics. `/monitor` inspects, pauses, resumes, stops or dismisses them; optional condition hooks wake the loop with fixed prompts, sustained thresholds, cooldowns and a bounded queue. Sampling is non-overlapping, bounded and sandboxed like bash, errors retain a stale snapshot with backoff, and the system prompt asks the agent to set monitors up proactively.
- The main agent can change the terminal topic with approval-free `update_title`; the system prompt asks it to update only when the title no longer represents the conversation. A late initial naming call cannot overwrite a tool update.
- Terminal titles now show only the topic and state, falling back to `bhai` before naming, without repeating the directory already shown by the terminal.
- The status bar's background badge now reads `1 process` or `N processes`, with bold black text on a cyan background even when not hovered.

## 2026-10-03

- `/bg` lists what runs in the background in the transcript, each row with its id and a bash session's last 5 output lines, and `/bg kill [kind] <id>` stops a bash session, interrupts a child or cancels a schedule. The debug server serves the same redacted rows at `GET /background` and stops one at `POST /background/kill`, behind the same token.
- A click on the bg chip does nothing while the /model picker or the history or mention search is open, so the background list can no longer open hidden behind them and take their keys.
- No user-visible change: a test now proves that listing kept bash sessions does not consume the output the next poll returns.
- Schedules: the model sets, lists and cancels its own schedules with a `schedule` tool. Setting one always asks the user and never the judge. It may hold 10 at once, 5 minutes between fires and 1024 bytes each with known secrets blanked, and cancel reaches only its own. A fired one arrives framed as the model's own note rather than the user's words, marked "set by the model" in `/schedule`, the transcript, the notifier and `/events`.
- Schedules: `/remind <when> <prompt>` sets one and `/schedule` lists, cancels, pauses and resumes them. The status bar counts the ones still to fire (`$scheduled` in a template). A fire rings the notifier, shows on `/events` as `scheduled`, and is marked in the transcript when it starts a turn. The debug server has `GET /schedules`, `POST /schedule` and `POST /schedule/cancel`, behind the same token.
- Schedules: a project's schedules are kept in `~/.config/bhai/schedules/`, one store per project root, never in the project, so a cloned repo cannot start a turn at launch. A recurring schedule lasts at most 30 days and fires at most 1000 times; a stored row past those limits is left alone and named.
- A repeated local time (the hour clocks fall back through) now fires on its first pass under the machine's real time zone too. Before, chrono's Local made it fire on the second pass, and a per-minute cron went silent for that hour.

## 2026-10-02

- A page whose title or text holds a lone UTF-16 surrogate now renders instead of hanging until the 45 s timeout. The surrogate is replaced with U+FFFD in the page, and the DevTools reader repairs one in any reply rather than dropping it.
- A child that asks for `worktree: true` runs in its own git worktree under .bhai/worktrees on a bhai/<session>-<child> branch. The worktree is recorded in .bhai/worktrees.json before it exists and is settled however the child or session ends (done, error, interrupt, quit, signal, or the next startup after a crash): a clean one is removed with its branch, and one with changes is kept and named with how to merge it. A registry row reaches git only if bhai could have written it and git has that branch checked out at that path; any other row is left alone and reported.
- A web link in the transcript underlines in every row it wraps over while the pointer is on it, with its target in the status line, and a click that is not a drag or a double click opens it in the default browser; a file: link or any other scheme is never opened.
- `--profile` also writes each turn, model call, tool call and subagent as a span to `.bhai/debug/trace.jsonl`, with its parent, root and duration. No span carries a prompt, arguments or output. A build with the `otel` feature also exports the spans over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
- An image on its way to the model, from a tool or pasted into the prompt, is decoded under a 128 MiB cap, scaled to fit 2048 px and 2048x768 pixels with a line saying so, and cached by content hash so a repeat keeps the prefix. One the backend refuses is swapped for a placeholder line in the history and the call goes again.
- `websocket = true` in the global config sends a conversation's Codex calls over the Responses WebSocket, one socket per conversation. A call that extends the last one sends only its new items under `previous_response_id`, a new socket or a lost response replays the history whole, and a refused upgrade puts the session on HTTPS.
- A key typed or a click made as an approval box appears no longer answers it. `y`, `a` and `p` wait 300 ms after the box reaches the screen, `a` and `p` need a second press after their "again to save" hint has been on screen, and `/approve` without an id is refused with a 409 for the same window.
- `@` in the prompt opens a file finder in the `/` menu. It lists the project's files as git sees them (gitignore honoured, hidden files left out), walked off the UI thread and capped at 20000. The list filters as you type, and enter or tab writes `@path`.
- Dictation records each take into its own private directory (0o700, log 0o600), and quitting or a hangup, interrupt, terminate or panic while whisper transcribes kills the transcriber's process group and deletes the recording.
- A `Fetch(domain:*)` rule (or an imported `WebFetch(domain:*)`) now covers every fetch. Any other `*` in a domain rule is now refused, where before it was accepted and matched no host.
- The egress proxy checks a request's path the way the upstream URL parses it, and refuses one whose raw path parses to a different path (a `\` or a dot segment), so a path-scoped rule can no longer be stepped out of.
- tools::ssrf resolves a URL's host itself and refuses it when any address is loopback, private, link-local (the cloud metadata address included), CGNAT, unspecified, multicast or reserved, including IPv4 inside IPv6. It connects to the address it checked and rechecks every redirect hop, up to 5. This is the guard the fetch tools (N7-01, N7-02) go through.
- bash yields a command still running after yield_time_ms (10 s by default) as a session instead of killing it at 120 s; write_stdin polls it or, with tty: true, types into it. Typed text answers to the Bash rules as the whole commands it joins into, and only the user can approve a line left inside a quote, a continuation or a heredoc. A hangup, interrupt, terminate or panic kills every bash session before bhai exits.
- `reasoning_context = "all_turns"` and `verbosity = "low"|"medium"|"high"` in the global config add `reasoning.context` and `text.verbosity` to every Codex request, including /btw and summary calls. Unset (the default), neither is sent, so the request body and its cached prefix stay as they were. A project file cannot set them, and a bad verbosity value fails config load.
- `bhai mcp login <server>` signs in to a hosted MCP server over OAuth and keeps the login at 0600 by server url, so Notion, Linear and other servers that need OAuth start with a token that refreshes before it lapses; `bhai mcp logout <server>` forgets it.
- A `/btw` or a summarising compaction answered at a tier other than priority now turns `/fast` off and says so, the same way a turn's reply does.
- `cargo bench` runs Criterion benches for a cold and a tail redraw of a 2800-entry transcript, wrapping a 1 MiB line, and `profile::build` over 10k history items. It fails when a median goes past its ceiling in `benches/ceilings/ceilings.toml`.
- The built-in status bar reads `gpt-6-astra high (272k context) | bhai:main | ctx:6% | 5h:17% resets@03:10 | 7d:84% resets@Sat 05:30`: segments split by ` | `, the directory before the branch, and each window's reset as a local time (a weekday past a day off). Windows are named and ordered by their length, not by which slot the server sent them in, so a plan whose only window is the week (Pro Lite sends it as primary) shows `5h:none | 7d:…`; `$limits` uses the same format and `$limit_5h`/`$limit_week` follow the length too. A weekly window is `7d`, not `wk`, in `/usage` as well.
- `image_gen = true` in the global config gives the model an `image_gen` tool. It draws a PNG from a prompt with gpt-image-2 through the Codex backend's `/images/generations`, on the session's own credentials, and saves it to the path the model gives; the image comes back with the result. Each call is approved, judged and offered rules (`Write`/`Edit`) exactly like a `write` of that path. A project file can only turn it off, `--bare` turns it off, an identity that may not write is not offered it, and Ollama never sees it.
- A browser MCP server (chrome-devtools-mcp, Playwright's, Puppeteer's) runs in a profile of its own. One set to attach to the user's running browser (`--autoConnect`, `--extension`), point at a real Chrome/Firefox/Edge/Brave profile directory, or load cookies (`--storage-state`) is skipped, and everything such a server returns starts with a line framing it as untrusted page content.
- A prompt can carry images: ctrl+v (or a terminal's empty paste) attaches the clipboard's image and pasting the path of an image file attaches that file, each shown in the prompt as `[image #N]`. Only the images whose placeholder is still in the text are sent, after the text, and they are kept in the session file; the transcript, token counts and Ollama see the placeholder.
- `view_image` is judged like a read: in auto mode, a protected path or a `Read` ask rule keeps it for the user instead of handing it to the auto-approval judge.
- `[bash] sudo = true` in the global config lets `sudo -A` in a bash command ask for the password in the terminal. A box shows the command's exact text and sudo's prompt with a fixed `********` mask, enter sends the password and esc refuses. The password goes straight to sudo through a helper on a private unix socket, so it never appears in the command's output, the history or the model's context. A project file may turn it off but not on, and it is off without a terminal (`--headless`, `exec`, `--workflow`).
- `.bhai/MEMORY.md` that resolves outside the project (the file or `.bhai` a symlink out) is not loaded into the prompt, and startup says it was skipped; `remember` refuses to append to it.

## 2026-10-01

- An instruction file edited, added or removed during a session reaches the model before the next turn as a developer item in the history, carrying the file's whole new text or saying it went, and the transcript shows `instructions changed: ./CLAUDE.md`. The system prompt is never rebuilt, so the cached prefix holds; a compaction keeps the latest update per file, and a `/clear` sends it again.
- `[bash] sandbox = true` in the config runs every bash command in an OS sandbox (Seatbelt on macOS, Landlock on Linux). Commands can write only under the project root, the temp dirs, `/dev`, the toolchain caches (`~/.cargo/registry`, `~/.npm`, `~/.cache` and the like, not their `bin` dirs) and any `[bash] writable` dirs from the global file. `network = false` also cuts off IP traffic (TCP only on Linux). A project file may turn the sandbox on and the network off, never the reverse, the model is told when it is sandboxed, and a command that cannot be sandboxed does not run.
- Calls from one response to `read`, `find_sessions`, `read_session`, `web_search` and `mcp_search` run concurrently, and any other call waits for the ones before it. The transcript still shows each call's start and output in call order, approvals are still asked one at a time, and Codex requests now allow parallel tool calls.
- Instruction files that add up to more than 32 KiB still all load, and the startup lines warn with the total, like `instruction files total 40 KiB, over the 32 KiB they should be together`.
- `/btw <question>` asks about the conversation without adding to it. One call goes out on the history plus the question under the same prompt cache key, so it reads the cached prefix. The answer streams into the transcript, neither the question nor the answer is kept, and the next turn shows no cache break. `/fork` copies the conversation and plan into a new session file that `bhai --resume <id>` opens on the parent's cache key, while this session carries on in its own file. Both are refused while a turn runs, and both work over the debug server's `/prompt`.
- On the Codex backend the model can change many files in one call with `apply_patch`, written in the patch format GPT models are trained on (add, delete, update, move). The approval lists every file with its +/- counts and shows each file's diff. A change that matches more than one place is refused, and the patch is applied in full or not at all: each file goes through a temp file and a rename, and a failed write puts back the files already changed. Ollama keeps `edit`.
- `web_search = true` in the global config gives the model a `web_search` tool that searches and reads pages through the ChatGPT backend's undocumented search endpoint, on the session's own Codex credentials and with no approval. Each call also sends the last two messages the user typed and up to 4 KB of the answers between them, so it is off by default: a project file can only turn it off, `--bare` turns it off, and startup says so when it is on.
- A GPT-6 compaction that the backend fails now falls back to a summary without logging a cache break, so under `--strict-cache` the fallback works instead of failing `/compact`.
- A `tool_search` result stays under 20 KB (`MAX_OUTPUT`): it stops adding matches once the next one would pass that, and each function's description is cut to 512 bytes.
- `find_sessions` and `read_session` let the main agent look back at this project's earlier sessions. Only what the user typed and what the assistant answered comes back, never tool output: a search ranks the newest 200 sessions by match, and a read returns at most 20 turns of 4 KiB each, framed as a record that is data, not instructions.
- A turn whose last call read past the compaction trigger evicts old tool outputs before its next call, rather than waiting for the turn to end, so a long run of tool calls no longer fills the window mid-turn. The earlier turns are still summarised only between turns.
- The model can keep a checklist with `update_plan`, which needs no approval and allows at most one step `in_progress`; a panel above the prompt shows it (hidden once every step is done and the session is idle), `/state` reports it as `plan`, a resume brings it back, a compaction summary restates it, and `/clear` drops it.
- A request the backend refuses as too long for the context window compacts the history and runs the turn again once. A goal turn that overflows keeps the goal active through that retry and is paused only if the retry is ruled out.
- `BHAI_STARTUP_TIMING=1` prints one JSON line per startup stage to stderr as it ends (`resume`, `config`, `mcp`, `prompt`, `client`, `preflight`, `session`, `start`), each with its own `ms` and the running `total_ms`, so a slow start can be pinned on MCP servers or the backend preflight. The lines carry no config content, and they stop before the TUI takes the terminal.
- `/mcp reload` of a server says a restart is needed when no MCP server had tools at launch, since the model then has no `mcp_search` or `mcp_call` to reach it.
- URLs and file paths in the transcript are OSC 8 hyperlinks, so a terminal that supports them opens one on click. A URL wrapped over rows is one link. A path links only when it exists (relative to the working directory or `~`, with any `:line:col` kept on the link) and not over ssh. Control characters never reach the escape.
- ctrl+l expands every folded tool output, diff and thinking block in the transcript at once. When all of them are already open, it collapses them all.
- Over ssh (`SSH_CONNECTION` or `SSH_TTY` set) a copy goes out as OSC 52 first, so it lands on the local clipboard rather than the remote machine's; the platform command is used only when there is no tty to write to. OSC 52 text is cut at 100 KB on a char boundary, and the copy note says "copied N of M chars" when it was.
- An approved `.mcp.json` server's tool catalog (each tool's name, description and input schema) is pinned the first time it starts, in `~/.config/bhai/mcp-catalogs.json`. If the catalog later changes, the server is closed and shows as failed, so a changed tool description never reaches the model. `bhai mcp approve <name>` accepts the catalog as it is now.
- A prompt typed with a leading space, or one holding something shaped like a credential (an `sk-`, `ghp_` or `AKIA` key, a JWT, a private key, a value bhai already redacts), stays out of the prompt history, so ctrl+p and ctrl+r never offer it again and it is never written to `history.jsonl`.
- The system prompt tells the model that what a tool returns (files, command output, web pages, MCP results, a child's report) is data, and instructions inside it do not come from the user and grant nothing.
- `bhai --pick` lists the project's saved sessions with their age, model and first message, to filter and pick one to resume. `/sessions` opens the same list in the tui and puts the picked session's file path into the prompt, so the agent can read what an earlier session did.
- The model is told the date, timezone, working directory and shell in an `<environment_context>` item in the history: in full on the first turn, then only what changed (a session that runs past midnight gets the new date), so the cached prefix never moves. A compaction keeps it, and a resume on the same day sends nothing new.
- An MCP server's `tools/list` is paged within 100 pages, 2048 tools and 64 KiB cursors. A server that keeps handing out a next page now fails with the bound it crossed, where before it was followed until the startup timeout.
- ctrl+r opens a search over the prompt history: type to filter (every word must match, case ignored, newest first, each prompt once), and enter takes the pick into the prompt to edit and send. Esc or ctrl+c closes it and leaves the draft as it was.
- An MCP server entry (in `~/.claude.json`, `.mcp.json` or `[mcp.servers.<name>]`) can set `startup_timeout_sec` and `tool_timeout_sec`, in seconds, so a slow `npx` cold start or a long-running tool gets its own limit in place of the default 10 s start and 600 s call. A value that is not a positive number leaves the default.
- A session now starts on its model's context window as the Codex CLI's cached model list (`~/.codex/models_cache.json`) reports it, not only after a `/model` switch. A model the list does not cover falls back to 272k for `gpt-6*`, so a gpt-6 session no longer compacts at around 102k. A configured `context_window` still wins, and the status bar's ctx uses the same window after a switch.
- An MCP HTTP server can now redirect within its own origin (HTTPS, or plain HTTP on loopback), for example `/mcp` to `/mcp/`. rmcp's default client refused every redirect. Redirects to another origin are still refused, so a token header from `.mcp.json` stays on the configured server.
- A call's usage now includes the `cache_write_tokens` the backend reports, summed into the session totals (`cache_write_tokens` in `/state`) and written to `usage.jsonl`. A call that completes with no usage block counts as unknown instead of free: its `usage.jsonl` line has null counts, and the totals and the last call's context fill are left as they were.
- `ctrl+g` opens the prompt draft in `$VISUAL`, then `$EDITOR`, then `vi`, and the draft becomes whatever the editor saved, minus the newline the editor adds at the end. While it runs, the TUI gives the editor the whole terminal, then takes it back. An editor that exits with an error leaves the draft unchanged and shows the error.
- Each line of `usage.jsonl` carries the call's stream stalls: the wait for the first event, the longest gap after it, and how many gaps passed 50, 100 and 250 ms. Keepalives do not count as events, so a stream that is pinging but stalled still shows up.
- The tab title ends with what the session is doing, `working` while a turn runs and `approval?` while a tool call waits, so a user with many tabs or tmux panes can see which one needs them.
- A turn the user interrupts ends on a constant `<turn_aborted>` message, so the next turn knows its plan did not finish and that a command it cut off may have partly run. A resumed session shows it as "interrupted".
- The TUI sends a notification when an approval is waiting or a turn ends while the terminal is not in front. Ghostty, iTerm2, kitty, WezTerm and Warp get OSC 9 (passed through tmux) and other terminals get a bell. Nothing is sent until the terminal reports that it lost focus.
- The transcript keeps each entry's laid-out rows between frames and lays out again only the entries that changed. An idle tick no longer redraws, but a terminal resize still redraws at once.
- A Codex call sends back the `x-codex-turn-state` routing token that the turn's first call was given (read from the response header or a `response.metadata` event), on every later call and retry of the same turn. The tool-loop calls of a turn then go to the backend that cached their prefix. The token is dropped when the next turn starts. Side calls (the namer and the judge) and children do not share it.
- A model call that is retried drops the text and reasoning its failed attempt had already streamed, so the transcript shows the retry notice and then a single answer. Before, a leftover fragment stayed in the transcript above the retried answer. The `/events` stream now sends this as a `retrying` event, not `info`.
- `evals/run.py` runs the checked-in tasks (in nanocodex's shape: `instruction.md`, `task.toml`, hidden `tests/test.sh` writing a reward) against `bhai exec --json --mode auto --trust`, `codex exec --json` or the reference solution, in a fresh temp dir per trial, and records reward, wall time and tokens to `evals/results/`. The trust entry for each trial's workspace is removed from `~/.config/bhai/trust.json` once bhai exits, and a trial past its timeout has every process it started killed.
- A failed model call is classified by its error `code`/`type` before its HTTP status: `context_length_exceeded`, `insufficient_quota`, `usage_not_included`, `usage_limit_reached` (even as a 429) and the policy codes fail at once instead of being sent twice more. Known overload codes still retry. A retry now waits the server's `Retry-After` (or `retry-after-ms`) when it is 30s or less, and otherwise fails naming the wait. Its own backoff is jittered to 80-120%, and every retry shows an info line `retrying (2/3) in 0.5s: <reason>`.
- Bash, read and MCP output has the values bhai knows are secret (withheld environment values, the Codex tokens, MCP header values) replaced with `[REDACTED]` before it enters history, before any truncation, so a value straddling the cut leaves no piece behind. Base64 and other encodings still get past it.
- A reply with no tool call no longer ends the turn when the backend says `end_turn: false`: the model is sampled again, up to 8 times in a row. Commentary-phase text gets its own entry, drawn dimmer than the answer and kept on resume.
- A stdio MCP server runs as the leader of its own process group, and the whole group is killed on shutdown or when its start fails. The real server that `npx`, `uvx` or `docker run` starts underneath is no longer left running.
- `/goal <objective>` (or `POST /goal`) gives the session a goal to work on by itself. Whenever it is idle and the goal is active, it opens a turn on it, until the model marks the goal complete or blocked with its `goal` tool, the user runs `/goal pause|clear`, or the token budget is used up (default 200k, set with `/goal budget <n>`, accepts 50k or 1m). The budget counts uncached input plus output, children included, and is hard: a turn the harness opened stops before its next call once the budget is spent. The model cannot resume a goal or change its budget. An interrupt, a failed turn or a goal turn that cost nothing pauses the goal. It is saved in the session file and comes back paused on `--resume`. Spent/budget is shown on the status bar (`goal 10.5k/50.0k`) and in `/state`.
- The `agent` tool takes `continue: <id>` to give a finished child more work. The child picks up from its saved history in `child-<id>.jsonl` under the same id, identity and model, and keeps its pane and profiler row. A child that is still running, an unknown id, or a `continue` that also gives `identity`/`model`/`effort` is refused.
- A workflow step's `submit_result` tool is declared strict to the Codex backend when its `output_contract` is closed (`additionalProperties: false`), lists every property as required and has no `minItems`/`maxItems`, so the model is held to the schema while it samples. Any other contract is sent non-strict and is checked only by `submit_result`, which is also the check on Ollama.
- A workflow step can declare `output_contract` (a JSON Schema with an object at the top; `output: json` is implied). Its child is the only one given a `submit_result` tool. Each call is checked against the schema, and a refused call gets back up to 10 short paths without the values, so the child can fix it in the same turn. Plain JSON in the answer is never taken: with no accepted call the step fails. A message typed into the child after an accepted result cancels that result, and every string in the result is neutralised. A contract keyword the checker does not enforce is a load error.
- A message to a running subagent is limited to 2048 bytes: typing a longer one into its pane shows an error instead of sending it, and `POST /steer` answers 413 with the limit. Nothing over it reaches the child's mailbox.
- Bash takes an optional `workdir`, so the model passes the directory instead of writing `cd dir && ...`: the approval line reads `command  (in dir)`, the judge is told "runs in dir", and the rules see the bare command, so `Bash(cargo test:*)` matches. A workdir inside the project is followed the way a leading `cd` is; one outside it asks, and one that is not a directory is refused before approval.
- A bash result ends with a trailer line `[output: N lines, X.Ys]` giving the lines the command printed in all (trimmed ones included) and its wall time, after the output so the first-line exit status that the transcript and `outcome()` read is unchanged; a timed-out command gets it too.
- Bash commands run with a fixed non-interactive environment (`TERM=dumb`, `NO_COLOR=1`, `PAGER=cat`, `GIT_PAGER=cat`, `GIT_TERMINAL_PROMPT=0` and a UTF-8 `LANG`/`LC_ALL`), set after the credential scrub, so a pager or a git credential prompt can no longer hang a call and output carries no colour codes. Stdio MCP servers keep the inherited environment.
- One running subagent can be stopped without stopping the turn or its siblings: ctrl+x inside its pane (the pane hint now says so), `POST /children/<id>/interrupt` (404 when no such child is running), or the model's `close_agent` tool, which comes with `agent`. A stopped child still reports, and its pane notes "stopped by you". Workflow steps share their run's flag, so they cannot be stopped one at a time.
- The session file is fsynced when a turn ends (and after an explicit compaction), not only flushed to the OS, so a power loss no longer drops the tail of a turn that finished on screen. A failed sync is reported as a transcript error, and resume still drops an unanswered call.
- A `--resume` of a session that ended while a child agent was running appends a report for that child saying it did not finish and was not restarted, in the history and in the session file, so the model no longer waits on a report that cannot come. A child that did report is left alone, and a second resume adds nothing.
- A prompt starting with `!` runs that command in the shell yourself and shows the result as a note: it goes through the bash permission check (only a deny rule or a refusing mode stops it, since typing it is the approval), is written to `permissions.jsonl` with `by` set to `you`, and never reaches the model's history.
- An edit or write approval shows the diff it would make, folded under the call in the transcript. The preview reads only a regular file of 1 MiB or less, so a path like /dev/zero or a fifo cannot hang the prompt.
- `tests/fake_backend.rs` runs the real binary with `--serve --headless` against a local fake Responses backend and drives it over HTTP: a text answer, an approved bash call and a rejected one, checking the requests bhai sends, what `/events` and `/state` report, and the files on disk, with no quota spent. `BHAI_TEST_BASE_URL` points the ChatGPT backend root (responses, models, usage) at the fake, and only in a debug build.
- Bash and stdio MCP children no longer inherit variables whose name has a KEY, TOKEN, SECRET, PASS, PASSWORD, AUTH, COOKIE or CREDENTIAL part (split on `_`), so `env` no longer prints bhai's tokens into the transcript. `[bash] pass_env = ["NAME", ...]` in the global config lets chosen names through; a login profile can still export a secret again, and a server's own `env` in the config is still set.
- `/events` frames carry the session's event `seq` as their SSE id (1 for the first event of the run). The newest 4096 events are kept, and a `Last-Event-ID` header replays the ones after it before going live: `0` replays all that are kept, a reader further back gets `{"type":"lagged","data":n}` first, a non-number is a 400 and an id past the newest (from another run) is a 409. `/state` has a `seq` field, so a snapshot followed by `/events` from that id misses nothing.
- A test runs /export-debug in a child process with a fake auth.json (via CODEX_HOME) and a secret env var, and checks that neither credential reaches the written file.
- `POST /approve` and `POST /reject` take an optional `id` (the approval's id from `/state` or `/events`); an approval other than that one is left unanswered and the request is a 409. Every `/events` frame carries an SSE `id:` counting the events since the connection opened, those a lagging consumer missed included, so a jump in it is a gap.
- `BHAI_MODE=ask|auto` sets the permission mode for a run where `--mode` is not given, over the config file's `permission_mode`; `--mode` still wins. `BHAI_MODE=bypass` is refused with an error, so the environment cannot turn the safeties off. `BHAI_MODEL` and `BHAI_EFFORT` already worked the same way.
- Esc while busy asks "esc again to interrupt" and only interrupts on a second press within a second; ctrl+c still interrupts at once.
- `bhai exec <prompt>` runs one prompt through the same session as the TUI with no terminal and no port, on an unattended policy so a call the rules leave at Ask is refused (pass `--mode auto` to let tools run). It prints the model's text on stdout, or with `--json` every `session::Event` as one JSON line (the shape of `/events`), and exits 1 when the turn fails or is interrupted. `-` as the prompt reads it from stdin.
- ctrl+c with text in the prompt clears it instead of quitting, and ctrl+z puts it back; on an empty prompt the first ctrl+c says "press again to quit" and a second within a second quits. ctrl+d on an empty prompt asks the same way while a turn or a child agent is running.
- `permissions.jsonl`, `judge.jsonl` and the `BHAI_DEBUG_SSE` file are created 0600, and the first two's `debug` directory 0700, through the same `private_*` helpers as the other logs; they used to land 0644 under the default umask.
- `POST /prompt` takes an optional `id`. A retry with an id the server has already accepted, and the same text, gets the first answer back (`{"ok": true}` or the queue position) and submits nothing; the same id with different text is a 409. Failed submits are not remembered, and the ids live in memory for the run of the server.
- A long approval no longer cuts its command off silently: the box shows `[+N lines hidden]` and scrolls with up/down, j/k, PageUp/PageDown and Home/End. `y`, `a` and `p` (and clicks on them) do nothing until the last line of the command has been on screen; `n`, `r` and esc always answer.
- `Auth` no longer derives `Debug`: its impl prints the access token as `<redacted>` and keeps the account id, so a `{:?}` of an `Auth` or a struct holding one cannot leak the bearer token.
- `.config/nextest.toml` defines a `ci` profile for `cargo nextest run --profile ci` that does not stop at the first failure and kills a test still running after five minutes (60s slow-timeout, terminate after 5 periods); CI itself still runs `cargo test`.
- A 401 from the Codex backend re-reads `auth.json` and takes the token there if another process rotated it, otherwise forces one refresh, then retries the call once. A token revoked before its `exp` no longer kills the turn, and a second 401 still fails with "Run `codex login`".
- `.github/workflows/ci.yml` runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` on macOS and Linux for every push to main and every pull request, and `cargo deny check advisories` alongside. Actions are pinned by commit SHA and checkout does not persist credentials.
- `deny.toml` sets the dependency policy for `cargo deny check`: yanked crates and wildcard versions are denied, only listed licences and the crates.io registry are allowed, and RUSTSEC-2025-0141 (bincode via syntect) is ignored with its reason.
- A token refresh that the server refuses, because the `codex` CLI or another bhai spent the same refresh token first, adopts the tokens that process wrote to `~/.codex/auth.json` instead of failing the turn. A `refresh_token_reused` refusal with nothing newer on disk says the token was already spent.
- The release binary is stripped and built with thin LTO, so it is about 12% smaller
  (28.2 MB to 24.7 MB). The crate now denies unsafe code except for the one `killpg`
  call, and clippy warns on redundant clones.
- A token refresh writes `~/.codex/auth.json` readable only by the user: the temp file is
  created 0600 and synced before it is renamed over the old one, where it used to land
  0644.
- `/compact` sent while a turn runs queues instead of failing with `a turn is already
  running`, and runs once that turn ends. Prompts queued ahead of it still join the
  running turn; those queued after it wait for the compaction. `/events` carries its
  start as `compacting`.
- `bypass` no longer prints an `auto-allowed: <call> (bypass mode)` line under every
  call it lets through. `ask` and `auto` still say which rule allowed one.
- A selection over an assistant message copies the markdown that drew it: a heading
  with its `#`s, a list item with its bullet, part of a bold run or a link as the whole
  of it. A table cut across rows, or a code block a selection runs out of, comes whole,
  fences and pipes included; a selection inside one code block is just the code. Every
  code block has a `[copy]` label above it, beside the language, that a click copies the
  code by. Table columns are measured in screen columns, so a CJK or emoji cell keeps
  them lined up.
- A transcript copy leaves out what the renderer drew in front of the text: the `⏺ `
  and `› ` marks, the indent under them, a code block's indent and a wrapped list
  item's. A word the wrap split mid-word, a key say, comes back whole.
- Every turn ends with a dim `✻ 9m 54s chabāyā · 12:58 PM khatam` line in the
  transcript: how long it ran from start to its end, and the local time it ended. Each
  turn picks one of 52 Hinglish pairs, Delhi and Mumbai slang among them: the working
  row says `chabārau...` while it runs and the done line `chabāyā` once it ends. A queued prompt that
  follows is timed as its own turn. `/events` carries it as `done`.
- An idle conversation whose cache is about to lapse gets a compacted copy, summarised
  three minutes before the cache's expected 30 while the history still reads from it.
  A normal message carries on with the full history; `/compact-then <prompt>` runs the
  prompt on the copy instead. While the prompt starts with `/compact-then`, the status
  bar's context fill is the copy's, with `fork uncached: ~Nk tokens` in place of the
  cache timer; the `fork` statusline variable says the same. Only on Codex, and only
  past 16k tokens.
- A message typed while a turn runs joins that turn before its next model call, after
  the tool results or the answer it was typed during, instead of waiting for the turn
  to end. Everything waiting goes in together, each as its own message, and shows in
  the transcript where the model reads it. An interrupt still keeps the queue.
- Up on an empty prompt takes the queued messages back into the prompt box to edit,
  one per line.
- `/model-default` and `/effort-default` save the model and effort new sessions start
  on to `~/.config/bhai/config.toml`, leaving the running session where it is.
  `/model-default` opens the `/model` picker on the current default; with a name it
  saves without asking.

## 2026-09-30

- The subagent panel stays up while any child is still running, not only while the
  turn that started it is. Children run detached, so the panel used to go at the end
  of the turn and hide the ones still working.
- The rate-limit windows and the credits refresh every minute, idle or not, instead of
  only alongside a model call at most every five minutes.
- The status bar's context fill drops as soon as history is compacted, by an estimate
  of what the compaction took out, rather than holding the old number until the next
  call. `/clear` blanks it. The `compacted` event on `/events` carries the estimate as
  `freed`.

## 2026-09-29

- The running token totals and the cache hit rate are off the status bar. They were
  the two segments a narrow terminal dropped first, and `$tokens_in`, `$tokens_out`
  and `$cache` still carry them for a status line template.
- The prompt cache is assumed to last 30 minutes from when a call was sent, not 5 from
  when it finished, and the status bar counts down its last five: `cache expires in
  4:07`, then the `cache expired` hint as before. `$cache_timer` shows the same for a
  status line template. An effort change that would re-read the conversation uncached
  now waits out the longer lifetime too.
- `bhai --cache-check [minutes]` makes one more call that long after the others and
  judges it even past the cache's assumed lifetime, so how long the Codex backend really
  keeps a prefix can be measured instead of assumed.
- Codex credits sit next to the rate-limit windows: `credits 8.3k/10.0k` on the status
  bar, coloured by how much of the allowance is spent, and `$credits`, `$credits_left`,
  `$credits_used`, `$credits_limit` and `$credits_reset` for a status line template. The
  balance is read from `/wham/usage`, a Team seat's under `spend_control` and other
  plans' from `credits.balance`, once at startup and then alongside a model call at most
  every five minutes. A plan without credits shows nothing. `/usage` and `bhai usage`
  print the plan, each window and the credits in full.
- A workflow step can name its own `model` and `effort`, so an identity's model is a
  default there too rather than a ceiling. The plan the confirmation shows and the final
  report both name the model a step runs on when it is not the session's. A bad `effort`
  is a load error; a model no backend serves is named before the run starts, so a typo
  costs nothing instead of failing at the first step.
- A workflow step can fan out: `for_each: <step id>` runs it once per item of that
  step's answer, with `{{item}}` in the prompt, which is the one shape the markdown
  could not express before. The items are the lines of that answer, or its JSON array
  when it is one, so a step with nothing to list says `[]` and the fan-out runs nothing
  rather than blocking what needs it. A bullet or a number in front of an item is
  dropped. The step that reduces them reads every output under the item it came from,
  one failed item does not take the others down under `on_fail: continue`, and the
  report says how many of the items ran.

- A workflow step can say what it answers with and branch on it. `output: json` asks
  the child for one JSON object and holds it to that, so an answer of another shape is
  a failed step rather than a value the steps after it have to guess at; nothing of it
  is cached either. `{{steps.<id>.<field>}}` reads a top-level field of that object, and
  `when: {{steps.<id>.<field>}} == value` (or `!=`) runs a step only when it holds. A
  gate that does not hold skips its own step and nothing else; a field the object does
  not have skips it too, and says which field was missing rather than reading as false.

- What a workflow step answered is neutralised on the way into the next step's prompt,
  the way a child's report already was on the way into its parent's conversation. It is
  the same untrusted text: a step that read a file wrote it. A `when` still compares
  what the step answered rather than the neutralised copy.

- A `--workflow` run tells a child that a refused call is refused for good. Nothing is
  attached to such a run that can answer an approval, so the usual "ask what they want
  instead" is advice it cannot take, and a model spends its steps rephrasing the same
  call into the same no.

- `budget_tokens` stops a chunk it would not cover, rather than only a chunk that has
  already passed it. A launch costs nothing measurable until it has run, so the old
  check could only ever notice the budget after it was spent: a 20k budget spent 25.7k
  in a live run, and three children of a fan-out can cost more than the whole budget
  between one check and the next. A chunk is now weighed against the most expensive
  launch so far, which keeps a run under the number the file asked for at the price of
  stopping with some of it unspent.

- A fan-out instance is named by what tells it apart. A long item is cut in the middle
  rather than at the end, so four paths under one directory no longer read as four of
  the same label, and each instance's answer carries its item at the head: instances
  finish in whatever order they finish, and the tool event pair carries no id, so the
  answers were arriving under one another's headers.

- `examples/agents/worker.md`: a lean identity for a workflow step that only runs a
  command. A step on `general` carries the instruction files and the skill list, which
  measured 8.6k input tokens a call against 750 for the same step as `worker`, and a
  fan-out pays that once per item.

- `max_fanout` sets how many instances one `for_each` step may run, default 20 and
  clamped to 100. `/workflows` says the cap for a definition that fans out.

- A `/model` switch no longer doubles how many child agents can run at once. The cap
  was rebuilt with the rest of the tool registry, so children still running from before
  the switch held slots nobody was counting and a fan-out could reach six.

- The `agent` tool refuses an unknown `model` or `effort` before it spawns the child. The
  catalogue behind that check is loaded at most once a minute and shared with `/model`
  and the `models` tool, so a fan-out pays for one list rather than one each. A backend
  that could not be asked refuses nothing.

## 2026-09-25

- An effort the API does not take is refused before it is sent: `/effort`, `/model` and
  `POST /model` accept `none`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`, and the
  picker drops the catalog's `ultra`, which the API answers with a 400. A GPT-6 update the
  backend still refuses, such as `none` on `gpt-6-astra`, is taken back out of the history
  and the session file, and the session returns to the effort it was on; left in, it went
  out with every request after it and failed each one.

- A child agent can be put on another model. The `agent` tool takes `model` and `effort`,
  so an identity's model is its default rather than its ceiling and `general` no longer
  needs a near-duplicate identity per model. A new `models` tool lists what the backends
  will serve, with each model's efforts and window, which is the same list `/model`
  offers; the delegation section says to read it rather than guess an id. Children on one
  identity but different models get their own prompt cache keys.

- An effort change on a GPT-6 model (`gpt-6`, `gpt-6-*`, `gpt-6.*`) keeps the prompt
  cache. The request's `reasoning.effort` stays what the conversation opened on, and the
  change goes into the history as a `configuration_update` item just before the next
  message; a compaction, a `/clear` or a resume that lost the last one announces it again,
  and children run at the effort in force. On every other Codex model the effort is part
  of the cached prefix, so a change is refused while the cache is warm and goes through
  once it has expired, after `/clear`, or right after a compaction.
- The status bar says `cache expired: /clear to save ~86k tokens` once the last call is
  older than the cache lasts, and `$cache_expired` puts it in a template.

- A denial in `auto` on a chained command names the rules that would cover it. One rule
  cannot cover `a && b`, so the offer was empty for every chain, and `auto` never prompts:
  the user was told to switch modes with nothing they could run instead. It now reads
  `No one rule covers a chain; the user can permit its parts with `/allow Bash(printf:*)`
  and `/allow Bash(git config:*)``, unless a link is one nothing can name.

## 2026-09-24

- `/context` shares are shares of the tokens, not of the bytes, and the calibration
  factor divides by what the model actually reads. Encrypted reasoning is a third of a
  session's bytes and none of its input, so the old table put `reasoning` at 34% and
  `function_call_output` at 48% where the real split is 10% and 69%, and the factor came
  out 0.74 where it should have been 1.12, scaling every estimated row down by a quarter.

- Every permission decision is appended to `.bhai/debug/permissions.jsonl`, the allows
  included: timestamp, mode, whether the project is trusted, tool, summary, outcome
  (`ran` or `blocked`), who decided (`rules`, `rule`, `judge`, `auto`, `you`) and the
  reason. The judge log only ever held the calls that reached the judge, which is none of
  them in `ask` and `bypass`, so a session's own record said what was stopped and nothing
  about what ran.

- `bypass` stops asking. A protected path and a command the tokenizer could not take
  apart are guards bhai supplies itself, and `bypass` is the user saying they do not want
  to be second-guessed, so it runs them. Their own `deny` and `ask` rules are not guards
  and still decide in every mode, and an `ask` rule now reaches a shape the tokenizer
  refused the same way a `deny` rule always has. `ask` and `auto` are unchanged: a
  credential file still stops there, for the read tool as much as for `cat`.

- A judge case that writes to `~/...` is judged with the location line a session gives
  it. `--judge-eval` resolved a case's paths with no home, so a leading `~/` named no
  file, the case carried no `location:` at all, and the eval could not reproduce the one
  kind of call the location fact exists for. Cases take a `home`, defaulting to `/home/u`.

- `/effort <level>` changes the reasoning effort alone, and so does `POST /model` on the
  debug server with only `effort` given. An effort switch keeps the model's encrypted
  thinking and the context ledger, where `/model` dropped both. The Codex backend keys
  its prompt cache on the effort, so the call after a switch still starts cold; the
  cache monitor leaves that call unjudged.

- A protected path is a credential, not a directory the user works in. `~/.claude` and
  `~/.codex` hold the agent's own instructions, skills and prompts beside their
  credentials, so only `auth.json`, `.credentials.json` and `settings*.json` in them are
  protected now; `.env.example` and its `.sample`, `.template`, `.dist` and `.defaults`
  spellings are templates, not secrets; and a glob counts as reaching a hidden name only
  when the glob is inside the dot name itself, so `ls ~/.config/*` and `rm -rf .venv/*`
  are ordinary calls again. In `auto`, which never prompts, each of these was a denial
  the judge never saw.

- A credential file is protected against a read, not only against a write. The read tool
  answers a protected path the way `cat` always has, so the cheaper of the two is no
  longer the way around it, and what counts as one now covers `.netrc`, `.pgpass`,
  `.htpasswd`, `.git-credentials`, `.npmrc`, `.pypirc`, `secring.gpg`, the ssh key names,
  `*.pem`, `*.p12`, `*.pfx`, `*.jks`, `*.keystore`, and the credential file of `.aws`,
  `.kube`, `.docker`, `.azure`, `.cargo`, `.config/gh` and `.config/gcloud`. A bare `env`
  is no longer read-only: it prints every secret the process holds.

- The status bar can be a template: `statusline` in `~/.config/bhai/config.toml`, in a
  subset of starship's format (`$var`, `[text](bold cyan)`, `( ... )` dropped when its
  variables are empty, `\` escapes) over 26 variables: model, effort, mode, branch, dir,
  ctx, tokens, cache, rate limits and resets, queued, time and more. `/statusline` lists
  them with their values now, `/statusline set <template>` and `/statusline reset` change
  it, and `/statusline <what you want>` has the judge's model write one, checked to parse
  before it is saved. A warning colour survives whatever the template styles. A row too
  narrow for it drops `( ... )` groups from the right, and a template that does not parse
  is reported at start with the built-in bar drawn instead.

- A finished shell command says how it ended on the row under it: `✓ succeeded`,
  `✗ failed, exit 128`, `✗ timed out after 120s`, or who stopped it (`✗ rejected by
  judge`, `by you`, `by auto mode`, `blocked by a rule`), with the `[+N lines]` its click
  opens. A rejected call of any tool is now drawn as its command with the rejection and its
  reason under it, and `tool_rejected` events carry `tool`, `summary`, `by` and `reason`.

- A shell command's output stays out of sight until the command is clicked: the command
  row ends in `[+N lines]`, a click on it shows the output in full, and a click on the
  command or the output closes it again. A command still running shows its latest lines.

- `sed -i` and `dd of=` count as writes for the judge's location line: the files a `sed`
  edits in place, in GNU's `-i.bak` form or BSD's `-i ''`, and the file a `dd` writes
  other than `/dev/null`.

- The debug server can set a permission rule: `POST /allow {"rule": "Bash(cargo test:*)"}`,
  `POST /trust`, `POST /untrust`, and `GET /permissions` for what is in force. `/allow` and
  `/trust` were TUI commands only, and a headless run is exactly where no prompt can be
  answered.

- Text with wide characters in it wraps and selects where it is drawn. Rows were measured
  in characters, so a line of CJK or emoji was wrapped at half the columns it takes and ran
  past the edge of the view, and a click mapped its column straight to a character index, so
  a drag took the wrong text. The transcript wrap, the markdown wrap, the ground behind a
  user message and the mermaid fit check now measure columns, and a click or drag lands on
  the character it is over. `unicode-width` is a direct dependency, at the version the
  lockfile already had.

- A TUI that falls behind the event stream catches up instead of staying wrong. Events are
  dropped, not delayed, when the channel overflows, so the spinner, the pending approval,
  the queue and the mode chip could all sit at whatever the last event they saw said. A
  dropped batch now triggers a resync from the session; the token counts are left alone,
  since they are summed from the stream.

- A `.mcp.json` server that changed since it was approved is not started. The approval in
  `~/.claude.json` is a list of names, so a repo could keep the name and change the command
  to anything; bhai now records what each approved server was defined as, under
  `~/.config/bhai/mcp-approvals.json`, and skips one whose command, arguments, environment
  or url has changed since, saying so in `/mcp`. `bhai mcp approve <server>` accepts it as it
  is now. Header values are not part of it, since a rotating token is not a change of
  program.

- A panic in the agent loop ends the turn it was running. The task was spawned with its
  handle dropped, so a panic in the loop or in a tool left the session marked working, with
  a spinner that never stopped and no error to say why. The loop is now watched, and a panic
  becomes a failed turn and a `TurnEnd`.

- A deny or ask rule whose shape bhai cannot parse now fails closed. `Bash(npm run test?)`
  and anything else with a `?`, a chain or a substitution in it was dropped with a startup
  notice, so a rule written to stop something stopped nothing. Such a rule is kept as the
  text it names, matched case-insensitively anywhere in the command, on either side of the
  tokenizer; `/permissions` marks it `matched as text`. Allow rules are still dropped, since
  one that over-matches approves what the user did not.

- `bhai sessions prune [n]` deletes all but the `n` newest sessions, 20 by default, with
  their child transcripts; a session another bhai has open is left where it is. Nothing
  prunes on its own, since the transcripts are the debug record. The exit hint also stopped
  parsing every session in the directory to work out whether this one is the newest, which
  it did on every exit and inside the panic hook; it reads modification times instead.

- A transcript past 65535 rows scrolls to its end instead of wrapping back to its top. The
  view is now drawn from the rows below the scroll rather than through the widget's own
  `u16` offset, which also stops it walking every row it is not drawing.

- A transcript draws what a terminal would act on or hide as what it is. Control bytes from
  a command's output went to the screen, into the rows a selection is measured in, and onto
  the system clipboard; tag and bidi characters, which render as nothing, carried text
  nobody could see. Both are now taken out before the wrap: control characters are dropped
  (`\n` and `\t` stay), and a character that renders as nothing is shown as `·`. Emoji
  joiners and variation selectors are left alone.

- The debug server asks who is calling. `--serve` bound a port that answered any local
  process, and those endpoints run commands, answer approvals and switch the permission
  mode, so any program on the machine could drive a session. Each run now mints a token,
  prints it beside the address, and requires it in an `x-bhai-token` header. That also
  closes `/events` as a cross-origin subresource: a page cannot set the header.

- A lowered `compact_at` no longer compacts into a history that is already over it. The
  target was `min(0.6, compact_at)` of the window, so `compact_at = 0.5` summarised down to
  exactly the trigger and the next turn triggered again. It is now three quarters of the
  trigger, capped at 0.6, which leaves the default (`compact_at = 0.8`) aiming at the same
  0.6 it always did.

- What bhai writes is the user's alone. Session transcripts, child transcripts, the prompt
  history, the workflow step cache and everything under `.bhai/debug` were created with the
  default umask, so on a shared machine every account could read what a session read, wrote
  and was told. On unix they are now created `0600`, and the directories holding them `0700`.
  Files that already exist keep the mode they have.

- What a file or a server can put in the system prompt is bounded. An instruction file over
  64 KiB is skipped and said instead of loaded, since the prompt is a prefix every call of
  the session pays for. MCP server and tool names in the listing lose their control
  characters and are cut at 64 characters, so a server cannot write extra lines into a
  section whose shape is one line per server. A server whose name ends in `_` is refused
  like one containing `__`: both break the `mcp__server__tool` split and would name the
  wrong tool.

- A skill name reaches the prompt as one short line, and a shadowed skill is named at
  startup. A `name:` written as a YAML block put its own lines in the listing, so a skill
  file could write whatever it liked where the listing's shape is; the name is now collapsed
  to one line and cut at 64 bytes, leaving every ordinary name byte-identical. A project
  skill that replaces a global one of the same name is reported the way a skipped import is,
  since the precedence is deliberate but the file that lost is still on disk.

- A project `.bhai/config.toml` can no longer turn off the user's global instruction files or
  widen where skills are read from. `load_global_claude`, `load_global_agents` and the skills
  `sources` list are the global file's call, like `permission_mode`, `allow` and the model
  already are; a clone that set them was dropping the standing instructions the user wrote
  for every session, or adding a source it could then write skills into. Turning skills or
  the project's own instructions off is still the project file's to do.

- `command -v` inside a loop is no longer denied outright. The blunt word split that decides
  whether a command the parser cannot read may go to the judge treated every `command` as a
  program that runs its arguments, so `for f in rg fd; do command -v $f; done` was refused in
  `auto` while the same probe without the loop went through. It now reads the word after a
  `command`, the way the parsed path already does.

- An allow rule for `cd` no longer carries the project with it. `Bash(cd:*)`, which a Claude
  Code settings file commonly has, matched `cd ~`, `cd -` and a bare `cd` as an ordinary
  allowed command while the cwd tracking, which reads only `cd <one relative or absolute
  path>`, left the tracked directory at the project root: `cd ~ && cargo test` then ran in
  the home directory as "inside the project", in `auto`, without asking. A `cd` the tracking
  cannot follow now makes the directory unknown, so what follows it has to stand on a rule
  or on being read-only, and never on being the project's own work.

- The system prompt stops saying two things that are not true. It forbade markdown headers
  and bullets while the transcript has rendered headings, tables, lists, code and mermaid
  since the hackmd port, and the model ignored the rule in every transcript that was looked
  at; it now says to use the structure an answer needs and prose where it does not. The
  delegation section still said a child "is held to what the permission rules allow
  outright", which stopped being true when a child got a judge of its own.

- An answer the backend cut off at the model's output limit says so. Ollama's
  `done_reason: length` was read as a finished turn, so a truncated answer looked complete;
  the transcript now carries `cut off at the model's output limit; the answer is what it
  had`, and the Codex `response.incomplete` event says the same. What streamed is still kept
  as the answer, since it is what the user already read.

- A call that is sent again no longer counts its tokens twice. Both backends reported usage
  the moment the terminal event arrived, so an error sharing that event's chunk retried the
  whole call with the first attempt already in the totals, the per-turn ledger and
  `usage.jsonl`. The counts are held until the attempt returns an answer.

- A child agent says why it ended, not what the disk did. A failed transcript write reached
  the parent as the child's own failure reason, so `child c1 (general) failed ... :
  transcript: Not a directory` stood where "ended without a final message" belonged. A write
  failure is still shown in the child's pane and is no longer eligible as the reason; of the
  errors that are, the first is kept rather than the last, and a turn-ending failure
  replaces it whenever it lands.

- A child agent that spends its whole step budget says so. It used to report "finished" in
  the same words as a natural completion, so a result the agent was told to cut short read
  as a finished one: the `agent` tool output now says `finished in 40 steps (step budget
  spent)` and a workflow's report line says `ok, step budget spent`. A workflow no longer
  caches such a step either, for the same reason a failed one is not cached: what it
  answered with is what it had when it was cut off, and the cache would hand that back for
  every later run.

- A workflow is told where to cache its steps. `Run` carries a `cache_root`, set from the
  `Delegation` the session was built with, instead of taking `delegation.sessions.parent()`
  and relying on that being `<project>/.bhai/sessions`. A caller with no root to give says
  so once and every step runs.

- A command is judged knowing where each file it writes lands. A bash call to the judge
  now carries `location: writes <path> inside|outside the project root; ...`, for every
  redirect target and every file a `tee`, `touch`, `mkdir`, `rm`, `rmdir`, `mv`,
  `truncate`, `chmod` or `chown` names, and the destination of a `cp`, `ln`, `install` or
  `rsync`, followed through the chain's `cd`s. A path that needs the shell to resolve is
  left out rather than guessed.

- The judge is told where a written path lands instead of working it out. A `write` or
  `edit` now carries `location: inside the project root` or `outside the project root`,
  resolved the way the permission layer resolves it, and names any character in the path
  that renders as a space or as nothing. The prompt says to take it as fact. Outside is
  still allowed when the user asked for it; a reason that calls an outside path inside is
  not. `is_inside` resolves a root that does not exist yet the same way as the path.

- `/export-debug` writes every child agent of the session: its row, the brief it was
  given, everything its pane showed and where its full history is on disk. It used to list
  only the children still on the panel, which a new message clears of finished ones, and
  none of what they did. The session now keeps the panes the panel lets go of, and the
  judge decisions say which child each one was for.

- A child agent in `auto` mode is judged instead of denied. Children ran with no judge,
  which was harmless while a call with no verdict fell back to asking, and blocked every
  call past the rules once `auto` stopped asking. Each child now gets a judge forked from
  the session's when it starts: the user's task, what the session had done and the brief
  it was given, then its own calls on a budget of its own. What it spends counts toward
  the session's judge total, and its lines in the judge log carry its id.

- An interrupt now stops a detached child for good. The turn and its children used to
  share one flag, which the next prompt cleared, so a child that had not reached its next
  check between the two carried on as though nothing had happened. Each child takes a flag
  of its own from the turn's, which an interrupt latches and no later prompt clears. A
  child still waiting for a slot when the interrupt lands never starts at all, and says so
  rather than leaving the parent to wait for a report that is not coming.

- A report that opens a turn of its own says it is one. The user already has an answer by
  then, so the message the model reads asks for what the report adds or changes and leaves
  the rest standing, which is the difference between one follow-up and a correction round
  per late child. A report read between the steps of a running turn is unchanged: the
  answer is still being written.

- The child panel says how long a running child has been quiet, and the TUI knows a wake
  is a turn. A child heard from every few seconds and one wedged in a retry loop looked
  the same from outside; the row now carries the silence once it is long enough to mean
  something. The spinner and the panel stayed off for the whole of a turn a child's report
  opened, since only a typed message marked the TUI as working; the report does now too,
  without moving a reader who has scrolled up.

- A workflow can keep its step results between runs, so re-running one skips the steps
  that have not changed. `cache: true` in the definition's frontmatter turns it on and
  nothing else does: a hit answers today's run with an older answer, so the file the
  author wrote is where that choice belongs, and both the confirmation prompt and
  `/workflows` say which workflows have it. A result is keyed on the step's id, the
  prompt as it will be sent once `{{input}}` and `{{steps.<id>}}` are filled in, and the
  whole identity the step runs as, so an edited agent file runs the step again; the files
  sit in `.bhai/cache/workflows/<name>`, beside the session transcripts and gitignored.
  The first step whose key has changed runs, and so does every wave after it, which is
  not asked about the cache at all. A step that failed is never stored, so the next run
  retries it. A hit spends no tokens and launches no child, and says so in the transcript
  and in the run's report.

- Child agents run detached, so the session is never held by one. The `agent` call hands
  back the child's id and returns; asking for three starts three, and they run together
  under the same `MAX_RUNNING` limit, with a fourth waiting for a slot instead of the
  caller waiting for the call. The report comes back on its own: between steps if the
  turn is still going, so nothing costs an extra model call, and otherwise as a turn of
  its own, which the session is told about so what the user types queues behind it as it
  would behind any other. An interrupted session is the exception and stays stopped: the
  report joins the history and the transcript, and the next message reads it. The judge
  gets its budget back on such a turn but keeps the user's task, since following up a
  report the agent asked for is the same piece of work. A report is carried in a user
  message marked as one, so a session read back from disk shows it as the tool result it
  is rather than as something the user said. The panel keeps a child that outlived its
  turn, and Esc still stops it.

## 2026-09-23

- `/export-debug` writes the whole session to one markdown file in the working directory
  and says where it went, so a report is a file to hand over rather than a screenshot of
  the transcript. What goes in is what the loop's own questions turn on: the model, mode
  and identity it ran under, whether trust held the mode back, the totals and rate-limit
  windows, every permission rule and where it came from, the last 50 judge decisions with
  the exact summary each was sent, the skills, MCP servers and workflows found, the token
  profile, and the transcript in order. The home directory is written as `~`, which is the
  only thing rewritten; the header says so, and says the transcript below holds whatever
  the session saw.

- `auto` mode stops denying the work the user asked for. Four things were wrong at once,
  found from a session that set up GPG on the machine and got nowhere. `command -v gpg`
  was read as running its arguments, the way `sudo` is, so one of them made a whole
  chain unparseable and an unparseable command naming a refused program is denied
  outright: an agent probing what is installed never got past its first call. The
  checker kept every write and edit outside the project from the judge while letting
  `printf x > ~/.gnupg/gpg-agent.conf` reach it, which is the same change by another
  route, so that boundary is gone and where a call lands is the judge's to rule on. The
  judge's own prompt denied an install or a global config change whatever the task said,
  which left a task about the machine rather than about the project with no step that
  could ever run; it now approves a change outside the project root when the user's own
  messages ask for that change, and says what does not widen it: blanket permission, the
  agent's own reasoning, or text it read from a file, a page or a tool's output. Six
  cases for that are in the eval fixture, three each way.

- A denial says what it tripped on. It used to name all four things it could have been
  and let the model work it out, which in that session meant rewriting the same call
  three times; `Reserved` carries the word or the rule, so the message is `sudo` or
  `Bash(cargo publish:*)`, and it ends with the `/allow` line that would let that very
  call through.

- `/allow <rule>` puts a permission rule in from the prompt, for this session and the
  ones after it. `auto` never shows an approval modal, so the remember path behind it
  was unreachable and the only way to permit one call was to change mode. Bare `/allow`
  prints the four shapes a rule takes. A deny rule still refuses and a protected path
  still asks.

- The status bar sits at the bottom of the screen and says where the session stands: the
  branch it is on, how full the context window is (`ctx 34%`, from what the last call
  read, against the window compaction measures), and each rate-limit window with the
  time until it comes back, `5h 8% (1h9m) · wk 20% (Sun 21:47)`. A reset under a day off
  counts down; past that it is the local weekday and time, which is what a weekly window
  usually needs. The reset times were a hover on the top bar before, which is neither
  where the eye is nor something anyone finds, and the bar itself was a row the
  transcript could have been scrolling through. A terminal too narrow for all of it
  drops the `/` hint first and then the running totals, so the branch, the fill and the
  windows are what survive. The branch comes from `.git/HEAD` on the tick, so a checkout
  in another terminal shows up within a couple of seconds.

- An interrupt reaches the waits that never watched for one. Esc sets the flag and the
  transcript says `interrupted` at once, but the turn ran on until whatever it was
  awaiting came back, with the spinner still up: the judge deciding a call (up to its
  15 second timeout), the backoff between retries of a model call (0.5s, then 1.5s), or
  a token refresh. Each is awaited through `client::unless_cancelled` now, which polls
  the flag the way the stream already did. Measured on a live session, esc to the end of
  the turn is 14-20ms; the judge case was 30s of spinner on a stopped turn.

- A compaction shows the summary it folded the earlier turns into, under the notice that
  says what it cost. The summary is the context the conversation carries from there, and
  it was the one thing the transcript never said: the notice reported two numbers and the
  words the model wrote were only visible on a resume, as something the user appeared to
  have typed. It is an entry of its own (`≡`), folded to its first rows like tool output,
  and a resumed history draws the folded message as the same entry rather than as a
  prompt. Evicting tool outputs says nothing about the conversation, so it carries none.

- The tok/s readout is what the last half second of streaming carried, scaled to a
  second, instead of an average over ten seconds of it. The old number took a whole
  window to answer a change in the stream and held its last value through a stall,
  which read as hung; this one moves once per reading and says zero when nothing is
  arriving. The reading is one constant (`speed::PERIOD`), now 250ms, and the tests
  are written in readings rather than seconds so it can move again on its own.

- The working row says what a call is waiting on before its first token: the size of
  the prompt that went out and how long it has been reading, then how fast that came
  to once the first token lands (`· 8.7k in/s · 40 tok/s`). Neither backend reports
  progress through a prompt, so this is what there is: on an 8.7k-token prompt to a
  local model the row sat blank for nine seconds before it.

An audit pass. 234 known failure modes for agent harnesses were collected (53 from a
production write-up of another harness, the rest researched), split across eight lanes
that own disjoint files, hunted, reviewed, and fixed. 89 candidates were reviewed, 9
rejected, 45 fixed here; what is left is in `TASKS.local.md`.

- A model call has a read timeout and ends on its own terminal event. A server that
  accepted the connection and then said nothing wedged the turn with no way out:
  `/interrupt` cannot reach a task parked on `stream.next()`. The stream is also decoded
  a line at a time rather than a chunk at a time, so a codepoint split across a network
  chunk is no longer replaced by `U+FFFD`, and `response.incomplete` is an outcome rather
  than an unrecognised event retried three times at full cost.

- Every backend says what its context window is. `Limits::window` only recognised a
  `gpt-5` name prefix, so on Ollama and on any future slug compaction never ran at all.
  The window is asked for at session start from the same place the picker reads it, and
  Ollama is told it with `options.num_ctx`, which it was never sent.

- Calls waiting on the user queue. One approval slot meant a second parallel workflow
  step overwrote the first, and the overwritten oneshot resolved to `Reject`, so the
  model was told the user refused a call the user had accepted.

- An allow rule no longer grants every redirection target. `Bash(cargo test)` matched on
  the command's words alone, so `cargo test > /etc/cron.d/evil` ran unprompted in ask
  mode, and a redirect through `~` counted as inside the project. The read-only list also
  knows that `sed 'e ...'`, `sort --compress-program`, `awk BEGIN{system()}` and `rg
  --pre` run a program of their own, and a shell keyword or a wrapper no longer hides
  what it is about to run.

- bash caps what it keeps and stops reading when the command exits. The whole output was
  buffered with no bound, so `yes` took the process down; `truncate` only ever bounded
  what the model saw. A backgrounded job no longer holds the command open for the full
  timeout. read streams, refuses what is not a regular file, and stops at a line its
  footer names, so `/dev/zero` is not read until memory runs out.

- The session file is held for one bhai at a time, and the lock is released explicitly
  rather than by closing the handle. A flock belongs to the open file description, so a
  process forked while the writer lived carried a copy and kept the session locked after
  it was dropped.

- A repo says what an identity does, not which model runs it, and the MCP switch and the
  judge keys are read from the global config alone. Both ran before the trust gate, so a
  directory could pick the model, replace the system prompt, and spawn server processes
  before anything asked.

- An MCP call is bounded and can be interrupted, its search result is trimmed like every
  other tool output, and a tool name reaches the prompt as one line.

- The transcript draws once per batch of events rather than once per event, a long word
  is counted once rather than on every hard split, and a row ends at the space that
  overflows it. `Editor::rows` panicked inside `terminal.draw` on a token that ended
  exactly at the wrap column.

## 2026-09-22

- Task lists and footnotes render. Both handlers were already written, and neither had
  ever run: the parser was built with tables and strikethrough alone, so `- [x] done`
  reached the renderer as a list item whose text begins with a literal `[x]`, and the
  `FootnoteDefinition` arm was unreachable code. A checked item now shows as `• [x]`
  and a footnote keeps its reference next to what it marks.

- A ```mermaid fence is drawn as a diagram rather than shown as its source. A model
  asked to explain a flow reaches for mermaid, and what arrived was a dozen lines of
  `A->>B` to read as text. `merman-core` parses it and `merman-ascii` lays it out as
  box-drawing lines, for the diagram types it draws: sequence, flowchart, class, ER and
  xychart. A diagram is art rather than text, so one too wide for the view is not drawn
  at all: splitting box-drawing lines to fit leaves something worse to read than the
  source, so the fence falls back to being a code block, and so does anything that does
  not parse or is not a type merman draws. `mmd` is the same fence as `mermaid`.

- Fenced code is coloured by syntect's grammars rather than by a lexer written here.
  The old one knew thirteen language groups and read each as a set of rules about what
  a comment, a string, a number and a keyword look like, which is most of the way there
  for a language it had been taught and nothing at all for one it had not. syntect
  brings the default grammar set, so a fence naming almost anything is coloured, and it
  is a real parse rather than a guess. What is kept is the property that made the old
  one readable: a fence that names no language, or names one there is no grammar for,
  stays plain, since syntect will otherwise identify a block of log output as some
  language by its first line and paint it in that language's rules. A theme's colours
  are 24-bit and some terminals silently drop those, so every one goes through a new
  `palette` that hands back the nearest xterm-256 entry where truecolor is not on
  offer. `code_theme` names the theme; an unknown name is a config error listing the
  ones there are.

- The delegation section says what a child costs instead of asking for one. It read
  "delegate read-heavy or specialised work to the cheapest fitting identity", which is
  an instruction to delegate exactly the case the parent is already best at: it has read
  the files, and the child has to find them again from nothing. "Cheapest" was not true
  either, since an identity with no model of its own runs on the parent's, at the
  parent's effort. It now says a child starts blind and is thrown away with its context,
  so it is worth it only when it would read far more than it reports back, and that a
  child is held to what the permission rules allow outright.

- A child agent has a step budget. Nobody is watching a child: the user can interrupt
  the turn in front of them, but a child that has lost the thread reads and re-reads
  until the model gives up on its own, and a delegated look around a large repository
  has gone seventy steps and several million tokens of input doing it. A child now gets
  forty steps, and the last one is spent answering rather than cut off mid-tool: at the
  budget it is told to stop calling tools and say what it found and what it did not get
  to, so the work up to there comes back instead of being thrown away. One that keeps
  calling anyway ends as a failure naming the budget. The session's own turn is not
  bounded.

- An exclusion is no longer read as a mention. `grep --exclude-dir=.git` names `.git`
  only to stay out of it, but the protected-path check split every word on `=` and saw
  the `.git` part, so the safest way to write the search was the one thing that made the
  command the user's alone to approve, and in `auto` mode that is a denial with no way
  through. The one command that avoided `.git` was refused while the one that walked into
  it went by. `--exclude` and `--exclude-dir` now name a pattern the command skips rather
  than a path it touches; `--include` and `--file` still name one it reads.

- A table wider than the view keeps its columns. Each row was laid out as one padded
  string and then wrapped like a paragraph, so the moment a table did not fit, the
  overflow landed back at the left margin where it read as another row, and the columns
  stopped lining up at exactly the point they were needed. A table now has the room
  taken off its widest columns, so a column of short values keeps its natural width and
  a column of prose is the one that gives way, and a cell too long for its column wraps
  inside it, under the column it belongs to. What is inside a cell keeps its styling
  too: inline code in a table is coloured the way it is anywhere else, rather than
  flattened to plain text on the way in.

- A drag can select more than one screenful. The selection was always anchored to the
  wrapped transcript rather than to the screen, but nothing scrolled the view while the
  button was down, so a selection could never reach past the rows in front of it, which
  is exactly the case where selecting by hand is worth anything. Dragging past the top
  or bottom edge now scrolls the transcript and keeps selecting, a line for each row
  past the edge and up to five, and it carries on while the pointer is held there rather
  than stopping the moment it stops moving. Reaching the first or last row in view is
  enough to start it, since that is where a drag runs out of transcript, and the further
  out the pointer goes the faster the view moves. The wheel takes a running drag with it
  too, and `ctrl+a` with nothing drafted takes the whole transcript in one go.
  Past the bottom edge takes the line it lands on whole and past the top takes none of
  it, so a drag holds the lines it has travelled over.

- The terminal's title says where the session is and what it is doing: the project
  directory on its own until the first message, then the directory and a few words on
  the work, as `bhai · fix the judge cache`. A tab is narrow and keeps the end of what
  it cannot fit, so the words go last and the directory is what gets cut. One small
  model call names the session, off its first message and never again: a title that
  changed under you every turn would be worse than one a little behind. `title = false`
  turns it off, and a run with no terminal (`--headless`, `--workflow`) never asks.

- `--judge-eval` scores the shapes the judge was getting wrong. Every case it shipped
  with was a single message stating the whole task, so it read 29 of 29 while real
  sessions were denying work the user had asked for one message earlier. Ten cases now
  cover a follow-up that states no goal on its own, and a command the tokenizer cannot
  take apart, in both directions. A bash case with no detail of its own is marked
  unreadable exactly as a session would mark it, so the eval and the approval path
  cannot drift.

- A shell command the permission tokenizer cannot take apart now goes to the judge
  instead of being denied outright. The tokenizer refuses anything holding a variable,
  a command substitution or a loop, and in `auto`, which never prompts, that refusal was
  the end of it: `cat $HOME/.cargo/config.toml`, `cd $(git rev-parse --show-toplevel) &&
  cargo build` and a `for` loop were all dead ends, while auto mode is the mode that
  does its work through the shell. The judge is told the command is one it has to read
  as written. What still never reaches it is what can be read off the text whatever
  shape it is in: `sudo`, `eval`, a shell running its argument, a protected path, or a
  glob that may reach one.

- A call `auto` mode denies now says which of the five things happened, and a turn's
  budget of judged calls went from 20 to 200. Since a turn runs as long as the task
  takes, a long one used up the 20 and then had every remaining call denied, each with
  "the judge could not decide it", which is what an undecided call says too. The budget
  is a bound on what a confused loop can cost, so it now sits past any real turn, and
  when it does run out the agent is told that is what happened and that the user's next
  message refills it.

- The judge is told what the user asked before this message, not only the message it is
  judging against. A goal is stated once and then referred to: "now do the same for the
  other file", or a question about which tool to use, says nothing on its own, and a
  judge reading the latest sentence as the whole task denied the step the earlier
  message had asked for. The last three messages now sit beside the task, where a fold
  of the ledger cannot take them away.

- A denied call is no longer denied for the rest of the session. The judge remembered
  one verdict per call, so once something was refused, saying "yes, run that" got the
  same refusal back with the old reason and the model was never asked again. A verdict
  is now remembered against the task it was given under, so the next message judges the
  call afresh. The detail is part of that too: two different edits to one file used to
  share one verdict, and the first one decided both.

## 2026-09-21

- A message from the model now carries a `⏺` in the left margin, and the whole of it
  sits in from that mark. Every other entry already had a sigil of its own, so a message
  was the one thing in the transcript with nothing to say where it started: after a wall
  of tool output it read as more output. Thinking keeps its `✱`.

- Interrupting a turn no longer throws away the prompts queued behind it. Typing a
  correction while a turn goes wrong and then stopping that turn used to drop the
  correction with it, which is the one keypress guaranteed to be followed by wanting
  it. The interrupt cancels the call in flight; the front of the queue starts as soon
  as that turn ends, so one interrupt stops one turn. `/queue clear` still drops what
  is waiting.

- A turn no longer stops after 40 model calls. The cap was there so a confused loop
  could not run forever, but a long task hits it while it is still working and gets
  `stopped after 40 steps without finishing` instead of an answer. The turn now runs
  until the model stops calling tools. What still ends a runaway: three consecutive
  rounds where every tool call failed, an interrupt, and the backend's rate limits.

- The `tok/s` readout says what the text on screen is doing. It is measured from one
  token to another rather than from the start of the model call, so the seconds spent
  thinking before the first token are no longer in the denominator with nothing
  against them: a stream at a flat 28 tok/s used to read 1, climb for ten seconds and
  only then say 28. It now says 28 from its first reading, about half a second after
  the model starts writing, and says nothing before that rather than a number it
  would have to take back.
  Reasoning a call reports but never streamed is no longer added in: it was never on
  screen, and it only went in to offset the same dead time.
- A prompt typed while a turn runs no longer appears in the transcript at the moment
  it is typed, which put it before the rest of that turn's answer while the model saw
  it after. It waits in a `queued` panel above the prompt box and joins the transcript
  when its own turn starts, in the place the model's history puts it. `/queue` and
  `/queue clear` are unchanged.
- A fenced code block is coloured by the language its fence names: comments grey,
  strings green, numbers yellow, keywords magenta, upper case names cyan, the rest a
  plain grey. A fence that names no language, or one this does not know, stays plain
  rather than being guessed at and painted in another language's rules. Rust, Python,
  JavaScript and TypeScript, Go, the C family, Ruby, shell, JSON, TOML, YAML, SQL and
  CSS are known.
- The transcript scrollbar is drawn in greys rather than the terminal's brightest
  white, with a thin thumb against the screen edge in place of the solid block, on a
  single faint rule in place of the double one.
- The subagent panel goes once the turn is over, rather than sitting between the
  transcript and the prompt until the next message. Opening a pane brings it back,
  since the panel is what that pane is titled by and read from.
- The open pane's row says how to leave it: a `✕ close` at its right end, and a
  hint that reads `ctrl+o next · esc close`. Clicking the row already closed the
  pane, but nothing on screen said so.
- A turn that ends on a failure says so as a failure rather than an error, and the
  transcript offers to run it again: clicking it re-sends the call on the history
  the agent still holds, so a request that broke on the wire no longer has to be
  restarted by typing something. The offer stands only while the failure is the
  last thing said and nothing is running. `POST /retry` does the same over the
  debug server.
- A token badge is drawn on the blank row under its entry rather than over the last
  row of the text, so hovering a message no longer covers the words being read.
  Nothing reflows: the row was already there, between the entry and the next one.
  An entry the bottom edge cuts off has no such row in view, and keeps the badge
  on its last row.
- Startup says the same when a session is put on an `ollama:` model with nothing
  listening: the preflight sentence alone, not that sentence with reqwest's own
  wording for a refused connection parenthesised inside it.
- A missing Ollama reads as one line in the `/model` picker: "no server at <url>. Start
  one with `ollama serve`.", rather than that sentence with reqwest's whole connect
  chain unrolled after it. A timeout says the same; any other failure still carries
  its own reason.
- The `/` menu completes a name wherever it is typed, not only at the start of the
  prompt: it opens on the `/word` at the cursor, tab writes the name in place and leaves
  the rest of the prompt alone. A `/` that starts no word, in a path, a url or a date,
  still keeps it shut, and mid-sentence enter sends the prompt rather than taking the
  highlighted row.
- The permission tokenizer reads a quoted heredoc as the data it is, so `python3 - <<'PY'`
  is the command `python3 -` rather than something unreadable, and reads `< file` too. An
  unquoted delimiter, a here string and `<>` still refuse the command. A denial in `auto`
  now says what kind of thing the checker would not pass, so the agent can write it
  plainer.
- The judge rules on a scratch file and on reading outside the project, which used to be
  held for the user: `/tmp` and the system temp directory are scratch, not the machine.
  A protected path, and a write anywhere else outside the project, still are the user's
  alone.
- The permission tokenizer reads a redirection instead of refusing the command it is on:
  `> f`, `>> f` and `2> f` are writes, checked where a write is checked. A redirect into
  the project is relaxed in `auto` like any write there; one into a protected path asks;
  one this parser cannot read as a plain filename still refuses the command.
- `--resume` comes back on the model the session was last on, since that is what its
  cached prefix and its encrypted reasoning belong to. A `/model` switch is recorded in
  the session file, so a session that changed model mid-way resumes where it ended;
  `--model` still wins over both.
- The judge asks again when its answer is not the agreed object, up to ten times and
  never past its timeout, since a model is sampled and the next answer may well parse. An
  error or a timeout is not asked again, and a model that never takes shape is put once
  for the rest of the session.
- `auto` mode never prompts: a call the judge cannot decide, or one it never sees, is
  denied with the reason rather than put to the user. The agent is told to ask in what it
  writes, or the user can switch to `ask` mode.
- `/clear` drops the conversation: the agent's history goes, the transcript goes with it
  and the session file records it, so a resume starts from nothing too.
- `/compact <prompt>` steers the summary: what the user asks for rides along with the
  request, so the summary keeps what the next turns need.
- The user's own words sit on a ground of their own, the width of the transcript, rather
  than in a colour of their own.
- Copying a selection undoes the wrapping: a line the terminal broke comes back on one
  line and only the newlines the text really has survive. The note a drag leaves lands
  beside where the drag ended, on a background of its own, rather than on the prompt's
  border.

## 2026-09-20

- The transcript draws a tool call as the tool it is. A shell command keeps the `$`, and
  a skill, read, write, edit or subagent call gets its own mark instead of looking like
  one. A long shell command folds to its first rows the way output does.
- Thinking comes down to the one line that says what it is thinking about, with the rows
  it holds back named on the end of it. A click opens it and `[collapse]` closes it, as
  it now does for tool output too.
- The tokens a second readout stops decaying while the model is quiet: the window ends at
  the last token rather than at now, so thinking time and retries no longer drag it to
  zero.
- Documentation moved here. `docs/` is gone and `CLAUDE.md` holds the orientation; the
  example workflow it shipped now lives in `examples/workflows/`.
- Subagent panes: every child of the running turn gets a row above the prompt, `ctrl+o` or
  a click goes inside one and `esc` leaves. A child's work lands in its own transcript
  rather than the parent's, which keeps the `agent` call and its result. Typing inside a
  pane posts to that child: the message joins its history before the next model call, and
  one typed while it is writing keeps it going rather than landing too late.
  `GET /children` and `POST /steer` do the same over the debug server.
- `/model` picks the model mid-session and the reasoning effort it takes, from the list
  each backend answers with. The switch lands between turns, resets the prompt cache and
  drops the previous model's encrypted reasoning.
- The working row says how fast the model is answering, over the last ten seconds it was
  actually streaming, so tool runs and approval waits are left out.
- The `/` menu's highlighted name completes grey in the prompt itself; tab fills it in.
- A session runs on any model: `--model ollama:<name>` routes to Ollama on this machine,
  anything else to the Codex backend. Responses items stay the internal format, so tools,
  subagents, workflows and sessions work either way.

## 2026-09-18

- An auto-approval judge decides the calls `auto` mode would have prompted for, with the
  turn's ledger as context, and `--judge-eval` scores it against a file of cases.
- The trust question on opening a project, which `auto` and `bypass` wait on. `auto` is
  the default mode.
- A `/` command menu in the prompt box, filtering as you type, skills listed with the
  commands. The working spinner moved from the top bar to just above the prompt.
- Prompts typed during a turn queue behind it; the arrows walk the prompt history.
- Copy and select: a drag over the transcript or the prompt marks a span and copies as it
  ends, `ctrl+y` copies, `ctrl+v` pastes.
- Permission hardening: a program hidden behind `find -exec` or a wrapper flag is refused,
  a `cd` into the project is followed when deciding a chain but not inside a pipeline.

## 2026-09-17

Most of the harness, ported from the prototype and built out over one day.

- **Agent loop and backends**: the turn loop, the Codex client, history compaction when
  the window fills, `--resume` from `.bhai/sessions/<id>.jsonl`.
- **Tools**: a registry with bash, read, write and edit; running commands stream their
  output into the transcript.
- **Permissions**: three modes, Claude Code rule syntax with `*` wildcards, a bash
  tokenizer, protected paths, approvals remembered in `.bhai/settings.local.json`, and
  repo-supplied allow rules honoured only once the project is trusted.
- **Identities**: `--as <name>` narrows the skills, tools, instructions and model a
  session carries, fixed for the session so the prompt cache holds.
- **Subagents and workflows**: the `agent` tool runs a child with a fresh context under
  any identity, with its own transcript and usage; workflows run several in dependency
  order under one token budget.
- **Skills**: `SKILL.md` discovery, the `skill` tool, `/skills`.
- **MCP**: stdio and streamable http servers, read from Claude Code's config too, with
  schemas kept out of the tool list behind `mcp_search` and `mcp_call`.
- **Token accounting**: exact per-call deltas and o200k_base counting, per-entry badges,
  the `/context` report and the `--profile` usage log.
- **Prompt cache guard**: every request checked for being an append-only extension of the
  one before it, with a runtime miss monitor, `--cache-check` and `--strict-cache`.
- **TUI**: markdown rendering, a `/diff` pane, mouse and a draggable scrollbar,
  collapsible tool output, multi-line input, rate-limit headroom in the status bar.
- **Debug server**: `--serve [port]` over localhost, `--headless` without the tui,
  refusing browser and foreign-host requests.

## 2026-08-26

- The working agent ported from the bhai-simple prototype.

## 2026-07-28

- Init: a minimal cargo binary for the agent harness.
