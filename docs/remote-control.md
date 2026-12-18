# remote control

how a phone reaches bhai sessions on a laptop, what each part can see and do, and the exact wire format a phone app implements. the setup itself is in the README under "relay remote control".

## the parts

- **the machine key**, `~/.bhai/control-key.pem`: one ECDSA P-256 key per user per machine, mode 600. the relay knows a machine only by this key's public half (the machine id is its SHA-256). it signs the machine's relay logins, pairing answers, device certificates and handshakes, and it never leaves the machine on the paired-device path.
- **a device key**: each phone makes its own P-256 signing key (the iOS app keeps it in the Secure Enclave) and is paired with a machine by a yes typed on that machine. the machine lists its devices in `~/.bhai/devices.json`, mode 600.
- **the relay**, `bhai relay`, behind an HTTPS proxy: the meeting point. machines dial out to it over WebSocket, phones call its `/api` routes, and it carries requests between them. it never needs model credentials or a machine's or a phone's private key. it keeps what a phone registers for pushes, and sends them when it is given an APNs key; see "pushes". it also keeps a phone's notes, sealed by the phone; see "notes".
- **the machine daemon**, `bhai daemon`: one per user, started at login or by the first `--rc` or `bhai pair`. it holds one link to the relay, lists every live session on the machine, starts new ones in allowed folders, stops them, forwards each session's control routes, answers pairing, and opens the end-to-end channels.
- **a session's own link**: a `--rc` session links to the relay itself only when no daemon carries it there. it carries only the legacy machine-key path, never a paired device.

## pairing a phone

run `bhai pair` on the machine. it prints a QR and a `bhai://pair?...` link with the relay the daemon is linked to, the machine id, the machine's public key and its name. none of that is secret. the phone scans it, makes its key, and sends a pairing request through the relay. the machine answers with a fresh nonce of its own, and both screens show the same six digits, hashed from both public keys and both nonces. `bhai pair` prints the phone's name, its device id and the code, and asks `y/N`. answer `y` only when the codes match: a relay that put its own key in the middle would show a different code. on yes the machine records the device and hands the phone a certificate, the machine key's signature over the device's key, id and pairing time.

pairing is open only while `bhai pair` runs; a request otherwise gets `pairing_closed`. requests expire after 5 minutes, at most 4 wait at once and 20 are taken per run, and the relay allows 20 pairing calls a minute from one address.

`bhai devices` lists the paired devices; `bhai devices revoke <id or name>` revokes one. the machine reads the list at every handshake and on every frame, so a revoked phone is refused from its next request, on channels it already has open too.

## logging in

the relay hands out a single-use nonce (`GET /api/challenge`, 60s), and the caller signs it with its role and the relay's origin (`POST /api/auth`). the relay checks the origin against the one it was reached at, so a login signed for one relay is no good at another. roles:

- `laptop`, the machine's links: signed with the machine key. a laptop token is spent by the link it opens.
- `device`, a paired phone: signed with the device key, with its certificate. the relay checks the certificate against the machine key named in it, whose hash is the machine id, so it scopes the grant to that machine and rate-limits it without keeping any list of devices. a device grant opens `POST /api/e2e` and nothing else: it is refused (403) on the plain controller routes and (401) on the machine's link routes, and a certificate on any other role is refused, so a phone's key can never stand in for its machine.
- `controller`, the legacy phone: signed with the machine key copied from the old QR. see "the legacy path".

grants expire after 12 hours, and are capped per address and per machine, as are challenges, links and requests in flight.

## what the relay sees

on the paired-device path: which machine, which device (its certificate travels in the clear at login and in each hello: device id, name, public keys and pairing time), how large each request and reply is, and when. not the routes, not prompts, transcripts, tool output, files, titles, project paths or folders. every request is sealed on the phone and opened on the machine, under keys agreed through the relay that the relay cannot work out, and a relay that changes, replays or invents a frame is refused. it can still drop or delay traffic. it also holds what the phone registers with it in the clear: its push tokens, its mode and its quiet hours. of a phone's notes it holds the sealed bytes, and so how many there are, how large each is and when it changed, never what one says. and it keeps when each machine's daemon was last there, with the device ids that machine last listed. and the machine's daemon tells it, so it can push: how many sessions wait on an answer and how many work, an opaque key for each one waiting with how risky its approval looks (low, medium or high), and the ids of the devices still paired. during pairing it sees the phone's name and public key and both nonces, which is fine: the code binds the phone to the request the machine shows, and it is not a secret.

on the legacy path: everything. TLS ends at the relay's proxy, and the relay reads every request and reply in the clear, and can act as the phone, because the phone holds the machine key and the relay serves the page that holds it in a browser.

## what a paired phone can do

full control of the machine's remote-control surface, the same on either path:

- list every live session, read its state, snapshot and transcript index, and follow it live by long-poll (`events/poll`);
- send prompts and steers, answer approvals (each pending one carries a `risk` of low, medium or high with a reason), interrupt, retry, set goals and schedules, change model and effort, switch between `ask` and `auto`, run a shell command in the project, read files in the project and write ordinary ones;
- start a session in a folder under `[remote] roots`, optionally resuming a saved one of that folder and in `ask` or `auto`, and stop any session.

and what it cannot, enforced on the machine rather than the relay:

- start anything outside `[remote] roots`, or anywhere with no roots configured;
- switch a session to `bypass`, `/trust` a project, add `/allow` rules, or approve with a remembered prefix rule, by route or as a typed command (403). each of these makes later tool calls run without anyone being asked;
- upload a file that tools run or read as commands on their own: build and package files (`Makefile`, `build.rs`, `Cargo.toml`, `package.json`, `pyproject.toml` and the like), `.envrc` and `.env`, git and CI config, editor task config, and the agent's own instructions and config (`AGENTS.md`, `CLAUDE.md`, `.bhai`, `.claude`);
- get past the permission rules and protected paths, which apply to remote work as they do to the terminal.

the machine marks every request it carries from the relay (`x-bhai-remote`), and the session checks that mark; a terminal or a local client never sends it. requests inside frames go through the very function the daemon answers plain requests with, so the mark, the limits and request-id deduplication are the same on both paths. a shell command from the phone is still a shell command: these limits stop remote control from silently widening what runs without approval, they do not sandbox the phone.

## the legacy path

phones paired before device keys hold the machine key, from the QR `--rc` and `/rc` show. they still work, behind `[remote] legacy_controller` in the global config, `true` by default so the installed app keeps working. it is meant to be turned off once every phone is paired with `bhai pair`:

```toml
[remote]
legacy_controller = false
```

off, the daemon refuses every plain request (403, naming `bhai pair`), a session's own link stays down, and the TUI stops showing the QR with the machine key. the relay still grants such logins; the machine refuses what they ask. the config is read per request, so no restart is needed. these logins may still sign the older challenge without the origin (`bhai-rc-v1`); device logins never can.

the relay's own page at `/` is this path's client, for anyone without a phone app: it speaks only the per-session legacy protocol and holds the machine key, so it goes when the legacy path does and is kept until then, hardened rather than retired. it keeps the key in IndexedDB as a WebCrypto key that cannot be exported (a key an older page left as bytes in localStorage is moved over and the bytes removed at the next load), it has no way to show or copy the key again, and its script and style are files under a policy with nothing inline: `default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`. that stops injected markup from running and anything from reading the key out. it does not change what the relay is on this path: it serves the script, and a script it serves can sign with the key while the page is open.

to cut off every copy of the machine key, stop the machine's remote sessions and its daemon, move `~/.bhai/control-key.pem` aside, start again so a new key is made, and pair again. that also voids every device certificate, since they are signatures by the old key.

## pushes

a paired phone registers its APNs tokens with the relay, by kind (`alert`, `voip`, `liveactivity`) and by which of Apple's services they are for, and says its mode (`desk`, `away`, `drive` or `sleep`) and quiet hours. the relay keeps one record per device per machine: in memory, or with `bhai relay --data DIR` as one JSON file each under `DIR/devices/<machine id>/<device id>.json`, written by rename, mode 600 in directories of mode 700, and read again at start. it refuses a `DIR` others can enter. a record that says nothing is removed, at most 64 devices register per machine and 4096 in all, and past that a new one is refused rather than an old one dropped.

the relay sends pushes only when started with an APNs key:

```sh
bhai relay --data /var/lib/bhai-relay \
  --apns-key AuthKey_ABCDE12345.p8 --apns-key-id ABCDE12345 \
  --apns-team TEAM123456 --apns-topic com.example.app
```

the four flags come together. the key is the `.p8` file from the Apple developer account, mode 600, and never leaves the relay's host; the topic is the phone app's bundle id (VoIP pushes go to `<topic>.voip`, Live Activity pushes to `<topic>.push-type.liveactivity`). the relay signs an ES256 provider token with it, keeps that token for 50 minutes, and sends each push to the sandbox or production service as the token was registered. a token Apple no longer knows (410, or 400 `BadDeviceToken`) is dropped from the record.

a push says nothing about a session: an alert is the title `bhai`, a count (`2 sessions need you`), the machine id and an opaque key, marked `mutable-content` so the app can fetch the rest end to end before showing it. the same key is sent to a device once an hour at most, and a device takes at most 10 alerts in 5 minutes. 

the machine's daemon says when to. it follows its own list of cards, and whenever what it would say changes (after a second for changes to settle), and every 25s regardless, it sends the relay a frame on its link: how many sessions wait on an approval, how many work, a key and a risk level for each one waiting, and the ids of the devices `~/.bhai/devices.json` lists as not revoked. it sends them only to a relay that answered its link's upgrade with `x-bhai-relay: attention`, so a relay from before, which would drop the link at a frame it cannot read, gets none.

the relay tells only the devices the frame lists, which is how a revoked phone, whose certificate still logs in, is told nothing. each is told of what newly waits by one alert, however many are new, as its mode allows: `desk`, `away` and `drive` get the alert; `sleep`, and any mode inside its quiet hours, gets one only when one of the new approvals is `high` risk. a phone is not told later of what it slept through. the counts go to each listed device's Live Activity when the number waiting changes, and at most every 10s when only the number working does.

## several machines

a phone paired with several machines logs in once for each, as before: a grant is still for one machine and one device, and there is no grant for a device key as such. what joins them is `GET /api/device/machines`, which answers every machine that lists the calling device as paired, with whether its daemon is linked, when it was last there, and how many of its sessions wait and work; see [device state](#device-state).

a machine is in that answer on its own word only: the `devices` of its last attention frame. the certificate is not enough, since it stays valid after `bhai devices revoke`, so a revoked phone stops seeing the machine with the machine's next frame, 25s at most, whichever machine its grant is for, and each machine revokes for itself. the grant proves the caller holds the device key, and the machine says that key's id is paired with it, so nothing else needs to be granted. a machine that has sent no frame (a daemon from before them, or one that has not linked since the relay started without `--data`) is not listed; the phone still reaches it end to end.

the answer is joined by device id, so it lists several machines only for a phone that paired them under one key. a phone that makes a key per machine, so that neither the machines nor the relay can tell they share a phone, gets its one machine from each login and asks once per machine.

the relay keeps, per machine, when it was last there and the devices it listed: in memory, and with `--data` as `DIR/machines/<machine id>.json`, written once a minute for the machines that said something since, not at every frame, so a restart forgets at most the last minute. at most 4096 machines are kept, past which the one longest unseen goes.

## notes

a phone keeps its notes (what its owner decided, what to follow up) on the relay so they outlive the app, as bytes it sealed itself under a key the relay never gets: `GET`, `POST` and `DELETE /api/device/notes`, see [device state](#device-state). the relay holds each note's bytes, a size and the time it took them, in memory or with `--data` as `DIR/notes/<device id>/<note id>.json`, private as the device records are.

notes belong to the device key, not to a machine: they are kept under the device id, the hash of the phone's public key, and the grant only has to be that key's, whichever machine it logged in for. so a phone that pairs several machines under one key reads the same notes through any of them, and they stay when one machine is unpaired. a phone that makes a key per machine has one set of notes per key, and picks the one it keeps them under. revoking a device on a machine does not take its notes from it: they are its own, and the relay cannot tell a revoked device by its certificate anyway.

a note is at most 4096 sealed bytes, a device keeps at most 200 of them and 128 KiB in all (429 past either: delete some), and at most 1024 devices keep notes on one relay, past which a device with none is refused (429) rather than another's dropped.

## panic

freezing every machine at once is the phone's to do, not the relay's: it sends `POST /freeze` end to end to each machine it is paired with, all at the same time, and shows each one's answer. the relay has no panic route, because it has nothing a machine would take one from: a paired machine acts only on frames a device sealed, the device id it records (`x-bhai-device`) is the one its own channel proved, and a relay that could order a freeze by itself could also interrupt every session of every machine whenever it liked. so the relay sees a panic as it sees any request, as frames it cannot read, and keeps no log of one. what was frozen and by which device is in each machine's own audit log, as a `POST /freeze`. a machine that is offline cannot be frozen and answers 503 `machine daemon is offline` from the relay; its sessions go on until the phone reaches it. `GET /api/device/machines` says beforehand which machines are linked.

## the daemon

`bhai daemon run` takes `~/.bhai/daemon.lock`, listens on loopback behind a token written with its port to `~/.bhai/daemon.json` (mode 600), and records there which relay its link is up to, which is how a `--rc` session knows to leave remote control to it and how `bhai pair` knows which relay to put in the link. it reads the config and the key again on every reconnect, backs off up to a minute when the relay is away, and when another daemon with the same key takes the link it logs that loudly and waits 30s, doubling to 15 minutes, before taking it back. sessions it starts run on a terminal host with nothing attached, as `/minimise` leaves one, get the `PATH` the user's shell sets up, and keep running when the daemon stops; `bhai attach ID` takes one over. its end-to-end channels live in memory: when it restarts, phones say hello again.

## folder roots

```toml
[remote]
roots = ["~/workspace"]
```

only the global config sets them; a project's `[remote]` is ignored. a requested folder is resolved with `~` and a trailing slash allowed, and refused for `..`, a path outside every root, a symlink that leads out, or something that is not a directory. saved sessions are listed and resumed only for folders that pass the same check.

## not yet

- **end to end through a session's own link.** only the daemon link carries frames; a machine without a daemon is reachable only on the legacy path.
- **hiding the certificate from the relay.** the device's name and keys travel in the clear at login and in the hello.
- **calls, and telling again.** `drive` gets an alert like the rest, not a VoIP call. nothing is sent a second time for a session that keeps waiting, and nothing tells the relay a phone has seen an alert.
- **keeping a revoked phone's record out of the relay.** the relay knows a device by its certificate, which stays valid after `bhai devices revoke`. a revoked phone is sent no alerts and no counts, but can still keep its record and ask for its own test push.
- **alerts for a session with no daemon.** only the daemon says what waits; a session on its own `--rc` link alerts no one.

## wire spec

everything a phone needs to pair and talk end to end, byte for byte. `tests/vectors/e2e.json` has a worked example of every step with fixed keys, nonces, times and counters, and `swift tests/vectors/check.swift tests/vectors/e2e.json` recomputes all of it with CryptoKit.

### encodings

- **b64**: base64url without padding (RFC 4648 section 5). every binary value in JSON is b64.
- **public key**: an uncompressed P-256 point, 65 bytes `0x04 || X || Y`. CryptoKit: `x963Representation`.
- **signature**: ECDSA P-256 over SHA-256 of the message, 64 bytes `r || s`. CryptoKit: `signature(for: message).rawRepresentation` (it hashes the message itself), checked with `isValidSignature(_:for:)`.
- **machine id**: lowercase hex of SHA-256 of the machine's public key, 64 characters.
- **device id**: lowercase hex of the first 16 bytes of SHA-256 of the device's public key, 32 characters.
- **fields(a, b, ...)**: each field as a 4-byte big-endian length, then its bytes, concatenated. every signed or hashed message below is built this way. strings are their UTF-8 bytes, labels are ASCII, and a number is its own 8-byte big-endian field, written `u64be(n)`.
- **origin**: the relay as `scheme://host[:port]`, lowercase, no trailing slash, exactly as in the pair link, for example `https://bhai.zemse.in`.
- **times** are Unix seconds.

### the pair link

```
bhai://pair?v=2&relay=<origin>&machine=<machine id>&key=<b64 machine public key>&name=<machine name>
```

`relay` and `name` are form-urlencoded (a space is `+`). check that SHA-256 of `key` is `machine` before using it. the phone keeps `relay`, `machine` and `key`: they are all it needs to trust about the machine.

### pairing

`POST <origin>/api/pair/<machine id>`, no authorization, a JSON body of at most 4096 bytes:

```json
{"v": 1, "key": "<b64 device public key>", "name": "<1 to 64 characters, no control characters>", "nonce": "<b64, 32 random bytes>", "signature": "<b64>"}
```

no other fields are accepted. `signature` is the device key's over

```
fields("bhai-pair-request-v1", origin, machine id, device public key, name, phone nonce)
```

200 answers

```json
{"pairing": "<uuid>", "nonce": "<b64, the machine's 32 bytes>", "signature": "<b64>", "expires": <unix seconds>}
```

where `signature` is the machine key's over

```
fields("bhai-pair-offer-v1", origin, machine id, device public key, phone nonce, machine nonce, pairing id)
```

verify it with the key from the pair link; if it fails, stop, since someone else answered. the code is

```
d = SHA-256(fields("bhai-pair-code-v1", machine public key, device public key, phone nonce, machine nonce))
code = (d[0..4] as a big-endian u32) mod 1000000, as 6 digits with leading zeros
```

show it, then poll `GET <origin>/api/pair/<machine id>/<pairing id>`, which waits up to 20s for the answer:

| status | body |
|---|---|
| 202 | `{"status": "waiting"}`: ask again |
| 200 | `{"status": "approved", "certificate": {...}}` |
| 403 | `{"status": "refused"}` |
| 404 | `{"error": ..., "code": "unknown_pairing"}`: expired or unknown |

the pairing request is refused by the machine with `{"error", "code"}`: 400 `bad_request`, 401 `bad_signature`, 409 `pairing_closed` (no `bhai pair` running), 429 `busy`, 503 `not_linked`; and by the relay with `{"error"}` only: 400 (a malformed machine or pairing id), 429 (too many pairing calls from this address), 503 (the machine's daemon is offline) and 504.

### the certificate

```json
{"v": 1, "machine": "<machine id>", "machine_key": "<b64>", "device": "<device id>", "key": "<b64 device public key>", "name": "<name>", "created": <unix seconds>, "signature": "<b64>"}
```

no other fields are accepted. `signature` is the machine key's over

```
fields("bhai-device-cert-v1", machine id, device id, device public key, u64be(created))
```

`name` is not signed. check that `machine_key` is the pair link's key and the signature verifies, then keep the certificate as it is: it is sent, unchanged, at every login and hello.

### device login

1. `GET <origin>/api/challenge` answers `{"nonce": "<string>"}`, good once, for 60s.
2. `POST <origin>/api/auth`, at most 4096 bytes:

```json
{"nonce": "<nonce>", "role": "device", "origin": "<origin>", "public_key": "<b64 device public key>", "signature": "<b64>", "certificate": {...}}
```

`signature` is the device key's over the UTF-8 bytes of `"bhai-rc-v2\n" + origin + "\n" + "device" + "\n" + nonce`, where `\n` is the one byte 0x0a. 200 answers `{"token": "<string>", "machine": "<machine id>"}`; send `Authorization: Bearer <token>` on `/api/e2e`. the token lasts 12 hours; a 401 from the relay means log in again. a login is refused 401 for an unknown or reused nonce, an origin other than the relay's, a missing or invalid certificate, or a `public_key` other than the certified one.

### the handshake

every e2e message is `POST <origin>/api/e2e` with the bearer token, `Content-Type: application/json`, and a JSON envelope of at most 16 MiB. the relay passes the body and the answer through unread.

the phone makes a fresh P-256 key-agreement key (CryptoKit: `P256.KeyAgreement.PrivateKey()`; a software key is fine) and sends

```json
{"type": "hello", "v": 1, "certificate": {...}, "ephemeral": "<b64 its public key>", "time": <now>, "signature": "<b64>"}
```

with `signature` the device key's over

```
H = fields("bhai-e2e-hello-v1", origin, machine id, device id, phone ephemeral public key, u64be(time))
```

200 answers

```json
{"type": "accept", "v": 1, "channel": "<b64, 16 bytes>", "ephemeral": "<b64 the machine's public key>", "time": <the machine's now>, "signature": "<b64>"}
```

with `signature` the machine key's over

```
A = fields("bhai-e2e-accept-v1", origin, machine id, device id, phone ephemeral public key, machine ephemeral public key, channel, u64be(machine time))
```

verify it with the machine key; if it fails, drop the channel. the machine refuses a hello whose time is more than 300s from its clock, or one it has seen before.

### keys

```
shared = ECDH(phone ephemeral private key, machine ephemeral public key), the 32-byte X coordinate
salt = SHA-256(H || A), the two signed messages above, one after the other
phone-to-machine key = HKDF-SHA256(ikm: shared, salt: salt, info: "bhai-e2e-v1 phone to machine", 32 bytes)
machine-to-phone key = HKDF-SHA256(ikm: shared, salt: salt, info: "bhai-e2e-v1 machine to phone", 32 bytes)
```

CryptoKit: `sharedSecretFromKeyAgreement(with:)`, then `hkdfDerivedSymmetricKey(using: SHA256.self, salt: salt, sharedInfo: info, outputByteCount: 32)` once for each key. throw the ephemeral private key away once both are derived.

### frames

a request:

```json
{"type": "frame", "v": 1, "channel": "<b64 channel id>", "counter": <n>, "ciphertext": "<b64>"}
```

`ciphertext` is AES-256-GCM under the phone-to-machine key, with its 16-byte tag after it:

```
nonce = 4 zero bytes, then u64be(counter): 12 bytes
aad = fields("bhai-e2e-frame-v1", channel, "phone", u64be(counter))
ciphertext = AES-GCM-seal(key, nonce, aad, plaintext), then the tag
```

CryptoKit: `AES.GCM.seal(plaintext, using: key, nonce: AES.GCM.Nonce(data: nonce), authenticating: aad)`, then `sealedBox.ciphertext + sealedBox.tag` (not `combined`, which puts the nonce in front).

`counter` starts at 1 on each channel and goes up by one for each request. the machine takes each counter once, and refuses one that is 64 or more below the highest it has taken (409 `replay`), so requests may be in flight together and arrive in any order (the relay allows 8 in flight per device).

200 answers a frame of the same shape, for the same channel and the same counter, sealed under the machine-to-phone key with `"machine"` in the AAD. check both before opening it.

### requests inside frames

the plaintext of a request:

```json
{"id": "<uuid>", "method": "GET or POST", "path": "<daemon route>", "body": "<b64, empty for none>", "content_type": "application/json"}
```

and of its reply:

```json
{"id": "<the request's id>", "status": <http status>, "body": "<b64>", "content_type": "<type>"}
```

`id` works as the plain path's `x-bhai-request-id`: a POST sent again with the same id and the same request gets the first answer (with a different request, 409), so retry a start or a prompt under the same id, in a new frame with a new counter. `POST /sessions/new` starts once per id.

the routes are the daemon's, which are the relay's `/api` routes without the prefix:

| route | what it is |
|---|---|
| `GET /info` | the machine's `{"hostname", "name", "version"}` |
| `GET /sessions` | as `GET /api/sessions`, the daemon's list only: `{"sessions": [{"id", "title", "project", "working", "attached"}]}` |
| `GET /cards` | every live session's card in one list: `{"run", "cursor", "cards": [...]}`, see [following the list](#following-the-list) |
| `GET /events?since=<cursor>&run=<run>&wait=<seconds>` | the changes to that list after `cursor`, as a long-poll |
| `POST /freeze` | stop every live session acting on its own, see [freeze and the audit log](#freeze-and-the-audit-log) |
| `GET /audit?before=<n>&limit=<k>` | the remote changes made on the machine, newest first |
| `POST /sessions/new` | as `POST /api/sessions`: body `{"folder", "prompt"?, "model"?, "effort"?, "mode"?, "resume"?}`, answers `{"id", "prompt_error"?}` |
| `POST /sessions/<id>/stop` | as `POST /api/sessions/<id>/stop`: `{"stopped": true}` |
| `GET` or `POST /sessions/<id>/<route>[?query]` | as `/api/sessions/<id>/<route>`: the same session routes (`state`, `snapshot`, `card`, `events/poll`, `transcript/index`, `transcript/item`, `prompt`, `approve`, `upload` and the rest) |
| `GET /folders` | as `GET /api/folders` |
| `GET /saved?folder=<urlencoded>` | as `GET /api/saved?folder=` |

anything else is a sealed 400. the pending approval in `state` carries `"risk": {"level": "low" | "medium" | "high", "reason": "..."}`. a reply is sealed into a relay message after two more base64 layers, so a reply over 12 MiB of plaintext comes back as a sealed 413, and an upload body should stay under about 9 MiB.

### following a session

the session's SSE `events` stream is not carried; `GET /sessions/<id>/events/poll?since=<seq>&wait=<seconds>` is the same events as a long-poll. start from `GET /sessions/<id>/snapshot`, whose `state.seq` is the first `since`, then ask again with each answer's `cursor`:

| status | body |
|---|---|
| 200 | `{"cursor": <seq>, "events": [{"seq": <n>, "event": {"type": ..., "data": ...}}]}`, oldest first, at most 500; `cursor` is the last `seq` in it |
| 200 | `{"cursor": <since>, "events": []}`: nothing came within `wait` (at most 25, default 0) |
| 409 | `{"error", "code": "resync", "seq": <newest>}`: `since` is older than the 4096 events the session keeps, or newer than its newest, so it is from another run of it. refetch `snapshot` and go on from its `state.seq` |

`event` is what the SSE stream sends as `data`. a reply comes back as soon as one event is there, so while the model streams text a phone asks about as often as its round trip allows; a long-poll takes one of the 8 requests a device may have in flight. the relay waits 90s, so `wait` stays well inside it.

for a list, `GET /sessions/<id>/card?since=<seq>&wait=<seconds>` is the session in a few fields:

```
{"title", "project", "folder", "branch", "status", "working", "mode", "model",
 "goal": {"objective", "state", "note"} | null,
 "plan": {"done", "total", "current"} | null,
 "quota", "queued": <count>, "seq",
 "pending": {"id", "tool", "command", "options", "rule", "risk"} | null}
```

`status` is the first that holds of `approval` (something waits on an answer), `working`, `blocked` (the goal is blocked) and `idle`. `plan` is the session's plan, or else its goal's. `options` are the answers a phone may give, in order: `approve`, `approve_exact` (only when `rule`, the exact rule it would remember, is there) and `reject`. with `since`, the answer waits up to `wait` seconds (at most 25, default 0) while the card's `seq` is still `since`, so a watcher asks again with each answer's `seq`; any other `since` answers at once.

### following the list

the daemon watches every live session's `card` itself and keeps them in one list, so a phone follows all of them with one long-poll instead of one per session. `GET /cards` answers `{"run", "cursor", "cards"}`: each card is a session's `card` with three more fields, `id`, `attached` (a terminal is attached to it) and `activity` (unix seconds when what the card shows last changed; a change of `seq` alone is not one and is not sent). then ask `GET /events?since=<cursor>&run=<run>&wait=<seconds>` with each answer's `cursor`:

| status | body |
|---|---|
| 200 | `{"run", "cursor", "events": [{"seq", "type": "card", "card": {...}} or {"seq", "type": "removed", "id"}]}`, oldest first; a `card` event carries the whole card |
| 200 | `{"run", "cursor": <since>, "events": []}`: nothing changed within `wait` (at most 25, default 0) |
| 409 | `{"error", "code": "resync", "run", "seq"}`: `run` is another run of the daemon (it restarted) or `since` is older than the 1000 changes it keeps. refetch `/cards` |

### freeze and the audit log

`POST /freeze` (any body) does, for each live session: mode `ask`, its goal paused if one is active, its queue cleared, a pending approval rejected, its turn interrupted if one runs, in that order, so nothing it holds starts another turn once the interrupted one ends. it answers `{"frozen": [{"id", "steps": {"mode": 200, "goal": 200, "queue/clear": 200, "reject": 200, "interrupt": 200}}]}`, each step that applied with the status the session gave it.

the daemon records every remote POST, after it is answered, as a line of `~/.bhai/audit.jsonl` (mode 600; past 1 MiB it moves to `audit.jsonl.1`, replacing the one before): `{"n", "at", "device", "name", "method": "POST", "path", "request", "status"}`. `n` counts up across runs, `at` is unix seconds, `device` and `name` are the paired device's id and name (null on the legacy path), `request` is the request id. bodies are not kept. reads are not recorded. `GET /audit?before=<n>&limit=<k>` answers `{"entries": [...], "next"}`, newest first, the entries numbered below `before` (all when it is left out), `limit` 50 by default and 500 at most; `next` is the `before` for the next page, null at the oldest kept.

### device state

what a phone tells the relay itself, outside any channel, with the device login's bearer token. each body is JSON of at most 4096 bytes (8192 for a note). the push tokens, mode and quiet hours are a record per machine: a phone paired with two machines registers with each, under each one's token. the notes are the device key's, the same under any of its tokens.

`POST <origin>/api/device/push` registers APNs tokens:

```json
{"env": "sandbox" | "production", "tokens": {"alert": "<hex>", "voip": "<hex>", "liveactivity": null}}
```

`env` is the service the tokens are for (a build run from Xcode gets `sandbox` tokens, TestFlight and the App Store `production`). each kind named is replaced, `null` drops it, and a kind left out keeps its token. a token is 8 to 512 hex characters, as `deviceToken.map { String(format: "%02x", $0) }.joined()` gives. 200 answers what is registered, never the tokens, and `GET <origin>/api/device/push` answers the same:

```json
{"apns": true, "tokens": {"alert": "sandbox", "voip": "sandbox"}}
```

`apns` is whether this relay has a key to send with. send the tokens again whenever iOS hands out new ones; sending the same ones again costs nothing.

`POST <origin>/api/device/push/test` (no body) sends this device one alert: 200 `{"sent": true}`, 409 with no alert token registered, 410 when Apple no longer knows the token (it is dropped: register again), 429 past 10 alerts in 5 minutes, 502 when Apple refused or was not reached, 503 when the relay has no key. the alert's payload is

```json
{"aps": {"alert": {"title": "bhai", "body": "<text>"}, "sound": "default", "thread-id": "<machine id>", "mutable-content": 1}, "machine": "<machine id>", "key": "<opaque, at most 64 characters>"}
```

with `key` also as its `apns-collapse-id`.

an alert for a waiting session is the same, with `body` as `1 session needs you` or `<n> sessions need you`, and `key` naming one approval. the phone finds which by computing the key of each card in the daemon's `GET /cards` (`run` is that answer's) whose `status` is `approval`:

```
key = lowercase hex of the first 16 bytes of SHA-256("bhai-attention-v1\n" + run + "\n" + card id + "\n" + pending id as a decimal number)
```

a Live Activity update goes to the `liveactivity` token with `apns-push-type: liveactivity`:

```json
{"aps": {"timestamp": <unix seconds>, "event": "update", "content-state": {"waiting": <n>, "working": <n>, "risk": "high", "updated": <seconds since 2001-01-01>}}}
```

`risk` is the riskiest waiting approval's, left out when nothing waits or none says. `updated` is a `Date` as Swift's default `JSONDecoder` reads one, which is what ActivityKit decodes the state with. the activity's `ContentState` must decode from exactly these fields: any other it has must be optional.

`POST <origin>/api/device/mode` sets the mode and quiet hours:

```json
{"mode": "desk" | "away" | "drive" | "sleep", "quiet": {"start": 1320, "end": 420, "offset": 330}}
```

either field may be left out to keep what is there, and `"quiet": null` ends quiet hours. `start` and `end` are minutes of the day (0 to 1439) on the phone's clock, quiet from `start` up to `end`, past midnight when `end` is the smaller; `offset` is the phone's minutes east of UTC (-720 to 840), so send it again when the time zone or daylight saving changes. 200 answers `{"mode", "quiet"}`, as does `GET <origin>/api/device/mode`; a phone that never said is `away` with `"quiet": null`.

`GET <origin>/api/device/machines` answers the machines that list this device as paired, ordered by machine id:

```json
{"machines": [{"machine": "<machine id>", "online": true, "last_seen": <unix seconds>, "waiting": 2, "working": 3}]}
```

`online` is whether the machine's daemon is linked to this relay now. `last_seen` is when it last sent an attention frame (every 25s at most while linked) or, once offline, when its link went. `waiting` and `working` are the counts of its last frame on the link it has now, and `null` when it is offline or has not said yet. a machine that revoked this device, or never sent a frame, is not in the list, and the list may be empty. the grant may be for any machine the device key is certified on: the answer is the same.

`POST <origin>/api/device/notes` keeps one note:

```json
{"id": "<uuid>", "ciphertext": "<b64, 1 to 4096 bytes>"}
```

`id` is the phone's own name for the note, a UUID in any case, answered and listed in lowercase; a note sent under an id it has replaces that one, and the same bytes again change nothing. `ciphertext` is whatever the phone sealed: the relay never opens it, so the scope, the text and the phone's own times go inside. seal it under a key that outlives the app (CryptoKit: a 32-byte `SymmetricKey` kept in the keychain, `AES.GCM.seal(note, using: key).combined`, which is a fresh nonce, the ciphertext and the tag), not under a channel's keys, which last a session. 200 answers `{"id", "updated", "size"}`, `updated` being the relay's clock in unix seconds when it took the bytes and `size` their length.

`GET <origin>/api/device/notes` answers all of them, ordered by id:

```json
{"notes": [{"id": "<uuid>", "updated": <unix seconds>, "size": <bytes>, "ciphertext": "<b64>"}]}
```

`DELETE <origin>/api/device/notes?id=<uuid>` forgets one and answers `{"deleted": true}`, or `false` when there was no such note.

refusals are `{"error"}`: 400 (a malformed body, token, mode, quiet hours or note), 401 (log in again), 403 (a grant that is not a paired device's), 413 (a body or a note too large), 429 (too many devices registered, or this device's notes at their cap of 200 notes or 128 KiB: delete some), 500 (the relay could not write the record).

### attention frames

what the daemon sends up its `/daemon` link beside replies, as a text frame, once the relay's answer to the upgrade carried `x-bhai-relay: attention` (a comma-separated list of what the link takes):

```json
{"type": "attention", "waiting": 2, "working": 3, "items": [{"key": "<32 hex>", "risk": "low" | "medium" | "high"}], "devices": ["<device id>"]}
```

the whole state each time, not what changed: `items` are the sessions waiting on an approval (`risk` left out when the card has none), at most 256, and `devices` the paired devices not revoked, at most 64. the relay drops a link that sends any other frame that is not a reply, and a session's own link for this one too.

### errors

refusals outside a channel come in the clear, as the HTTP status and `{"error": "<message>", "code": "<code>"}`:

| status | code | meaning, and what to do |
|---|---|---|
| 400 | `bad_request` | a malformed envelope or field |
| 400 | `bad_frame` | the frame did not decrypt; its counter is not used up |
| 401 | `bad_signature` | a hello or certificate signature failed |
| 401 | `wrong_machine` | the certificate is for another machine |
| 401 | `stale` | the hello's time is more than 300s off: fix the clock |
| 403 | `unknown_device` | not paired with this machine: pair again |
| 403 | `revoked` | revoked on the machine: stop, and pair again only if the user wants |
| 404 | `unknown_channel` | the channel lapsed (30 minutes idle, 12 hours old, more than 8 for this device, or the daemon restarted): say hello again, then resend under the new channel |
| 409 | `replay` | that counter, or that hello, was already taken |
| 429 | `busy` | too many at once: wait |
| 503 | `not_linked` | the machine is between relay links: retry |
| 500 | `machine_key` | the machine cannot read its key |

the relay's own refusals have `{"error"}` and no code: 401 (log in again), 409 (too many requests waiting on the machine), 413 (over 16 MiB), 429 (busy), 503 (the machine's daemon is offline), 504 (no answer in 90s: check state before retrying).

### test vectors

`tests/vectors/e2e.json`: the machine and device keys as private scalars, their public keys and ids, a pair link, the pairing nonces, messages, signatures and code, a certificate's message and JSON, a device login string and signature, the handshake's ephemeral scalars and public keys, channel, hello and accept messages and signatures, the ECDH secret, the salt and both keys, and one frame each way with its nonce, AAD, plaintext, sealed bytes and envelope. byte strings are hex. ECDSA signatures are randomised, so check that each stored signature verifies over its message, and that yours verify, rather than comparing bytes; everything else must match exactly. `cargo test e2e::tests::test_vectors` checks the file against the Rust implementation, and `BHAI_WRITE_VECTORS=1` rewrites it.
