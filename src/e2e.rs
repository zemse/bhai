//! End-to-end remote control: a phone's own key, paired on the machine by a short code,
//! and a signed handshake into AES-256-GCM frames that the relay carries without reading.
//! The wire format is written out in docs/remote-control.md and pinned by
//! tests/vectors/e2e.json; every byte layout here is the one that document gives.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use aws_lc_rs::rand::SecureRandom as _;
use aws_lc_rs::signature::{self, EcdsaKeyPair, KeyPair as _};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

/// An uncompressed SEC1 P-256 point: `0x04 || X || Y`.
pub const PUBLIC_LEN: usize = 65;
/// An ECDSA P-256 signature as `r || s`, 32 bytes each.
pub const SIGNATURE_LEN: usize = 64;
/// The random nonce each side adds to a pairing.
pub const NONCE_LEN: usize = 32;

/// How long a pairing request waits for its answer.
pub const PAIR_TTL: Duration = Duration::from_secs(5 * 60);
/// How long pairing stays open after `bhai pair` last asked what is waiting.
const LEASE: Duration = Duration::from_secs(30);
/// Requests waiting at once, and in all, while one `bhai pair` runs.
const WAITING: usize = 4;
const PER_OPENING: usize = 20;
/// How far a handshake's time may be from the machine's.
pub const SKEW: u64 = 300;
/// How far behind the highest counter a frame may still arrive, each counter once.
pub const WINDOW: u64 = 64;
/// A channel lapses this long after its last frame, or this long after it opened.
const IDLE: Duration = Duration::from_secs(30 * 60);
const LIFE: Duration = Duration::from_secs(12 * 60 * 60);
/// Channels open at once for one device, and in all.
const CHANNELS_PER_DEVICE: usize = 8;
const CHANNELS: usize = 256;
/// The largest reply plaintext sealed into a frame: base64'd twice more on the way, it
/// still fits a relay's 16 MiB message.
const REPLY_LIMIT: usize = 12 * 1024 * 1024;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    aws_lc_rs::rand::SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system random source works");
    bytes
}

/// Each field as a 4-byte big-endian length and then its bytes: the one encoding every
/// signed or hashed message here uses, so no two field lists encode the same.
pub fn fields(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(parts.iter().map(|p| p.len() + 4).sum());
    for part in parts {
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// A machine's id: the lowercase hex SHA-256 of its public key.
pub fn machine_id(public: &[u8]) -> String {
    hex(&Sha256::digest(public))
}

/// A device's id: the lowercase hex of the first 16 bytes of its key's SHA-256.
pub fn device_id(public: &[u8]) -> String {
    hex(&Sha256::digest(public)[..16])
}

/// A P-256 signing key: the machine's, or in tests a phone's.
pub struct SigningKey(EcdsaKeyPair);

impl SigningKey {
    pub fn generate() -> Result<Self> {
        let pair = EcdsaKeyPair::generate(&signature::ECDSA_P256_SHA256_FIXED_SIGNING)
            .map_err(|_| anyhow!("cannot make a P-256 key"))?;
        Ok(Self(pair))
    }

    /// From a PKCS#8 document, as `~/.bhai/control-key.pem` holds.
    pub fn from_pkcs8(der: &[u8]) -> Result<Self> {
        let pair = EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, der)
            .map_err(|_| anyhow!("not a P-256 PKCS#8 key"))?;
        Ok(Self(pair))
    }

    /// From a 32-byte big-endian private scalar, for test vectors.
    pub fn from_scalar(scalar: &[u8]) -> Result<Self> {
        let public = Ephemeral::from_scalar(scalar)?.public();
        let pair = EcdsaKeyPair::from_private_key_and_public_key(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            scalar,
            &public,
        )
        .map_err(|_| anyhow!("not a P-256 private scalar"))?;
        Ok(Self(pair))
    }

    pub fn public(&self) -> Vec<u8> {
        self.0.public_key().as_ref().to_vec()
    }

    /// ECDSA P-256 over SHA-256 of `message`, as 64 bytes `r || s`.
    pub fn sign(&self, message: &[u8]) -> Result<Vec<u8>> {
        let signature = self
            .0
            .sign(&aws_lc_rs::rand::SystemRandom::new(), message)
            .map_err(|_| anyhow!("signing failed"))?;
        Ok(signature.as_ref().to_vec())
    }
}

/// Whether `signature` (64 bytes `r || s`) is `public`'s ECDSA P-256 SHA-256 signature
/// of `message`.
pub fn verify(public: &[u8], message: &[u8], signature: &[u8]) -> bool {
    public.len() == PUBLIC_LEN
        && public[0] == 4
        && signature.len() == SIGNATURE_LEN
        && signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, public)
            .verify(message, signature)
            .is_ok()
}

/// A P-256 key-agreement key, fresh for each handshake.
pub struct Ephemeral(aws_lc_rs::agreement::PrivateKey);

impl Ephemeral {
    pub fn generate() -> Result<Self> {
        aws_lc_rs::agreement::PrivateKey::generate(&aws_lc_rs::agreement::ECDH_P256)
            .map(Self)
            .map_err(|_| anyhow!("cannot make a P-256 key"))
    }

    pub fn from_scalar(scalar: &[u8]) -> Result<Self> {
        aws_lc_rs::agreement::PrivateKey::from_private_key(&aws_lc_rs::agreement::ECDH_P256, scalar)
            .map(Self)
            .map_err(|_| anyhow!("not a P-256 private scalar"))
    }

    pub fn public(&self) -> Vec<u8> {
        self.0
            .compute_public_key()
            .map(|key| key.as_ref().to_vec())
            .unwrap_or_default()
    }

    /// The ECDH shared secret with `peer`: the shared point's X coordinate, 32 bytes.
    pub fn agree(&self, peer: &[u8]) -> Result<Vec<u8>> {
        let peer =
            aws_lc_rs::agreement::UnparsedPublicKey::new(&aws_lc_rs::agreement::ECDH_P256, peer);
        aws_lc_rs::agreement::agree(&self.0, peer, anyhow!("invalid peer key"), |secret| {
            Ok(secret.to_vec())
        })
    }
}

fn decode(text: &str, len: usize) -> Option<Vec<u8>> {
    B64.decode(text).ok().filter(|bytes| bytes.len() == len)
}

/// What a phone signs to ask to pair.
pub fn pair_request_message(
    origin: &str,
    machine: &str,
    device_key: &[u8],
    name: &str,
    nonce: &[u8],
) -> Vec<u8> {
    fields(&[
        b"bhai-pair-request-v1",
        origin.as_bytes(),
        machine.as_bytes(),
        device_key,
        name.as_bytes(),
        nonce,
    ])
}

/// What the machine signs to answer a pairing request with its own nonce.
pub fn pair_offer_message(
    origin: &str,
    machine: &str,
    device_key: &[u8],
    phone_nonce: &[u8],
    machine_nonce: &[u8],
    pairing: &str,
) -> Vec<u8> {
    fields(&[
        b"bhai-pair-offer-v1",
        origin.as_bytes(),
        machine.as_bytes(),
        device_key,
        phone_nonce,
        machine_nonce,
        pairing.as_bytes(),
    ])
}

/// The six digits both screens show: the first four bytes of a SHA-256 over both keys
/// and both nonces, big-endian, modulo a million, zero-padded.
pub fn pair_code(
    machine_key: &[u8],
    device_key: &[u8],
    phone_nonce: &[u8],
    machine_nonce: &[u8],
) -> String {
    let digest = Sha256::digest(fields(&[
        b"bhai-pair-code-v1",
        machine_key,
        device_key,
        phone_nonce,
        machine_nonce,
    ]));
    let number = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    format!("{:06}", number % 1_000_000)
}

/// What the machine signs to certify a device.
pub fn certificate_message(
    machine: &str,
    device: &str,
    device_key: &[u8],
    created: u64,
) -> Vec<u8> {
    fields(&[
        b"bhai-device-cert-v1",
        machine.as_bytes(),
        device.as_bytes(),
        device_key,
        &created.to_be_bytes(),
    ])
}

/// What a phone signs to open a channel: its fresh key-agreement key, for this machine
/// at this relay, now.
pub fn hello_message(
    origin: &str,
    machine: &str,
    device: &str,
    phone_ephemeral: &[u8],
    time: u64,
) -> Vec<u8> {
    fields(&[
        b"bhai-e2e-hello-v1",
        origin.as_bytes(),
        machine.as_bytes(),
        device.as_bytes(),
        phone_ephemeral,
        &time.to_be_bytes(),
    ])
}

/// What the machine signs to accept: both key-agreement keys and the channel id.
pub fn accept_message(
    origin: &str,
    machine: &str,
    device: &str,
    phone_ephemeral: &[u8],
    machine_ephemeral: &[u8],
    channel: &[u8],
    time: u64,
) -> Vec<u8> {
    fields(&[
        b"bhai-e2e-accept-v1",
        origin.as_bytes(),
        machine.as_bytes(),
        device.as_bytes(),
        phone_ephemeral,
        machine_ephemeral,
        channel,
        &time.to_be_bytes(),
    ])
}

/// A channel's two AES-256-GCM keys, one for each direction.
#[derive(Clone, Copy)]
pub struct Keys {
    pub phone_to_machine: [u8; 32],
    pub machine_to_phone: [u8; 32],
}

pub const PHONE_TO_MACHINE: &[u8] = b"bhai-e2e-v1 phone to machine";
pub const MACHINE_TO_PHONE: &[u8] = b"bhai-e2e-v1 machine to phone";

/// The salt both keys are derived with: SHA-256 of the hello message and then the accept
/// message, as signed.
pub fn salt(hello: &[u8], accept: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(hello);
    hash.update(accept);
    hash.finalize().into()
}

/// HKDF-SHA256 of the ECDH secret, under [`salt`], once per direction.
pub fn keys(shared: &[u8], hello: &[u8], accept: &[u8]) -> Keys {
    use aws_lc_rs::hkdf;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt(hello, accept)).extract(shared);
    let expand = |info: &[u8]| {
        let mut key = [0u8; 32];
        prk.expand(&[info], hkdf::HKDF_SHA256)
            .and_then(|okm| okm.fill(&mut key))
            .expect("32 bytes is a valid HKDF-SHA256 length");
        key
    };
    Keys {
        phone_to_machine: expand(PHONE_TO_MACHINE),
        machine_to_phone: expand(MACHINE_TO_PHONE),
    }
}

/// Who sealed a frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Side {
    Phone,
    Machine,
}

impl Side {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Phone => b"phone",
            Self::Machine => b"machine",
        }
    }
}

/// A frame's 12-byte nonce: four zero bytes, then the counter big-endian.
pub fn frame_nonce(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

/// A frame's additional data: the channel, who sealed it and its counter.
pub fn frame_aad(channel: &[u8], from: Side, counter: u64) -> Vec<u8> {
    fields(&[
        b"bhai-e2e-frame-v1",
        channel,
        from.name(),
        &counter.to_be_bytes(),
    ])
}

/// AES-256-GCM: the ciphertext with its 16-byte tag after it.
pub fn seal(key: &[u8; 32], channel: &[u8], from: Side, counter: u64, plaintext: &[u8]) -> Vec<u8> {
    use aws_lc_rs::aead;
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_256_GCM, key).expect("a 32-byte key"),
    );
    let mut sealed = plaintext.to_vec();
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(frame_nonce(counter)),
        aead::Aad::from(frame_aad(channel, from, counter)),
        &mut sealed,
    )
    .expect("sealing into a Vec does not fail");
    sealed
}

pub fn open(
    key: &[u8; 32],
    channel: &[u8],
    from: Side,
    counter: u64,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    use aws_lc_rs::aead;
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).ok()?);
    let mut buffer = sealed.to_vec();
    let plain = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key(frame_nonce(counter)),
            aead::Aad::from(frame_aad(channel, from, counter)),
            &mut buffer,
        )
        .ok()?;
    Some(plain.to_vec())
}

/// What `POST /api/e2e` carries, either way.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Envelope {
    Hello {
        v: u32,
        certificate: Certificate,
        ephemeral: String,
        time: u64,
        signature: String,
    },
    Accept {
        v: u32,
        channel: String,
        ephemeral: String,
        time: u64,
        signature: String,
    },
    Frame {
        v: u32,
        channel: String,
        counter: u64,
        ciphertext: String,
    },
}

/// A request inside a frame: what the daemon's own routes take.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// A UUID; a repeated id gets the first answer, as `x-bhai-request-id` does.
    pub id: String,
    pub method: String,
    pub path: String,
    /// The body, base64url.
    pub body: String,
    pub content_type: String,
}

impl Request {
    pub fn new(method: &str, path: &str, body: &[u8]) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            method: method.to_string(),
            path: path.to_string(),
            body: B64.encode(body),
            content_type: "application/json".into(),
        }
    }
}

/// A reply inside a frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub id: String,
    pub status: u16,
    pub body: String,
    pub content_type: String,
}

impl Reply {
    pub fn bytes(&self) -> Vec<u8> {
        B64.decode(&self.body).unwrap_or_default()
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes()).unwrap_or(Value::Null)
    }
}

/// The counters a channel has taken: the highest, and which of the [`WINDOW`] below it.
#[derive(Default)]
struct Window {
    highest: u64,
    seen: u64,
}

impl Window {
    fn fresh(&self, counter: u64) -> bool {
        counter > 0
            && (counter > self.highest
                || (self.highest - counter < WINDOW
                    && self.seen & (1 << (self.highest - counter)) == 0))
    }

    fn take(&mut self, counter: u64) {
        if counter > self.highest {
            let shift = counter - self.highest;
            self.seen = if shift >= WINDOW {
                0
            } else {
                self.seen << shift
            };
            self.seen |= 1;
            self.highest = counter;
        } else {
            self.seen |= 1 << (self.highest - counter);
        }
    }
}

struct Channel {
    device: String,
    key: Vec<u8>,
    keys: Keys,
    window: Window,
    opened: Instant,
    used: Instant,
}

impl Channel {
    fn lapsed(&self, now: Instant) -> bool {
        now.duration_since(self.used) > IDLE || now.duration_since(self.opened) > LIFE
    }
}

/// The machine's word that `key` is its paired device `device`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Certificate {
    pub v: u32,
    pub machine: String,
    pub machine_key: String,
    pub device: String,
    pub key: String,
    pub name: String,
    pub created: u64,
    pub signature: String,
}

impl Certificate {
    pub fn issue(
        machine: &SigningKey,
        device_key: &[u8],
        name: &str,
        created: u64,
    ) -> Result<Self> {
        let machine_key = machine.public();
        let (id, device) = (machine_id(&machine_key), device_id(device_key));
        let signature = machine.sign(&certificate_message(&id, &device, device_key, created))?;
        Ok(Self {
            v: 1,
            machine: id,
            machine_key: B64.encode(machine_key),
            device,
            key: B64.encode(device_key),
            name: name.to_string(),
            created,
            signature: B64.encode(signature),
        })
    }

    /// The device's public key, if the machine key named here signed this and the ids
    /// are those keys'. Says nothing of whether the machine still lists the device.
    pub fn verify(&self) -> Option<Vec<u8>> {
        let machine_key = decode(&self.machine_key, PUBLIC_LEN)?;
        let key = decode(&self.key, PUBLIC_LEN)?;
        let signature = decode(&self.signature, SIGNATURE_LEN)?;
        let valid = self.v == 1
            && machine_id(&machine_key) == self.machine
            && device_id(&key) == self.device
            && verify(
                &machine_key,
                &certificate_message(&self.machine, &self.device, &key, self.created),
                &signature,
            );
        valid.then_some(key)
    }
}

/// A device paired with this machine, as `~/.bhai/devices.json` lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// The device's public key, base64url.
    pub key: String,
    pub created: u64,
    /// When it was revoked; a revoked device is refused at every handshake and frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registry {
    devices: Vec<Device>,
}

pub fn devices_path(home: &Path) -> PathBuf {
    home.join(".bhai/devices.json")
}

/// The devices paired with this machine, revoked ones included; none when there is no
/// file yet.
pub fn devices(home: &Path) -> Result<Vec<Device>> {
    let path = devices_path(home);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice::<Registry>(&bytes)
            .with_context(|| format!("cannot read {}", path.display()))?
            .devices),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Write the device list whole, readable only by the user.
pub fn save_devices(home: &Path, devices: &[Device]) -> Result<()> {
    let path = devices_path(home);
    let dir = path.parent().context("devices.json has a parent")?;
    crate::sessions::private_dir(dir)?;
    let staging = dir.join(format!(".devices-{}.tmp", crate::server::mint()));
    let text = serde_json::to_string_pretty(&Registry {
        devices: devices.to_vec(),
    })?;
    crate::sessions::private_write(&staging, &text)?;
    if let Err(e) = std::fs::rename(&staging, &path) {
        let _ = std::fs::remove_file(&staging);
        return Err(e.into());
    }
    Ok(())
}

/// The listed device `id` with `key`, unless it was revoked: what every handshake and
/// every frame checks, read from the file each time.
pub fn admitted(home: &Path, id: &str, key: &[u8]) -> Result<(), Refusal> {
    let listed = devices(home).map_err(|_| Refusal::UNKNOWN_DEVICE)?;
    match listed.iter().find(|d| d.id == id) {
        Some(device) if device.revoked.is_some() => Err(Refusal::REVOKED),
        Some(device) if B64.decode(&device.key).ok().as_deref() == Some(key) => Ok(()),
        _ => Err(Refusal::UNKNOWN_DEVICE),
    }
}

/// Revoke the device whose id starts with `which` or whose name is `which`; exactly
/// one must match.
pub fn revoke(home: &Path, which: &str) -> Result<Device> {
    let mut listed = devices(home)?;
    let matches: Vec<usize> = listed
        .iter()
        .enumerate()
        .filter(|(_, d)| d.revoked.is_none())
        .filter(|(_, d)| d.name == which || (which.len() >= 4 && d.id.starts_with(which)))
        .map(|(i, _)| i)
        .collect();
    let index = match matches.as_slice() {
        [one] => *one,
        [] => bail!("no paired device is called {which} or has an id starting with it"),
        _ => bail!("{which} names more than one device; use more of its id"),
    };
    listed[index].revoked = Some(now());
    save_devices(home, &listed)?;
    Ok(listed[index].clone())
}

/// A refusal the machine answers in the clear, before or outside any channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub code: &'static str,
    pub message: &'static str,
}

impl Refusal {
    pub const BAD_REQUEST: Self = Self::new(400, "bad_request", "malformed request");
    pub const BAD_SIGNATURE: Self = Self::new(401, "bad_signature", "signature does not verify");
    pub const WRONG_MACHINE: Self =
        Self::new(401, "wrong_machine", "signed for another machine or relay");
    pub const STALE: Self = Self::new(401, "stale", "the time is too far from the machine's");
    pub const UNKNOWN_DEVICE: Self = Self::new(
        403,
        "unknown_device",
        "this device is not paired with this machine",
    );
    pub const REVOKED: Self = Self::new(403, "revoked", "this device was revoked on the machine");
    pub const UNKNOWN_CHANNEL: Self = Self::new(
        404,
        "unknown_channel",
        "no such channel, or it lapsed: say hello again",
    );
    pub const REPLAY: Self = Self::new(409, "replay", "this was already received");
    pub const BAD_FRAME: Self = Self::new(400, "bad_frame", "the frame does not decrypt");
    pub const PAIRING_CLOSED: Self = Self::new(
        409,
        "pairing_closed",
        "pairing is not open: run bhai pair on the machine",
    );
    pub const UNKNOWN_PAIRING: Self = Self::new(
        404,
        "unknown_pairing",
        "no such pairing request, or it expired",
    );
    pub const BUSY: Self = Self::new(429, "busy", "too many requests; wait and try again");
    pub const NOT_LINKED: Self =
        Self::new(503, "not_linked", "the machine is not linked to a relay");
    pub const MACHINE_KEY: Self = Self::new(500, "machine_key", "the machine key cannot be read");

    const fn new(status: u16, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
        }
    }

    pub fn body(&self) -> Value {
        json!({ "error": self.message, "code": self.code })
    }
}

/// A pairing request, as the phone sends it.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PairRequest {
    pub v: u32,
    pub key: String,
    pub name: String,
    pub nonce: String,
    pub signature: String,
}

/// A device name worth showing: 1 to 64 characters, none of them control characters.
fn plain_name(name: &str) -> bool {
    let count = name.chars().count();
    (1..=64).contains(&count) && !name.chars().any(char::is_control)
}

enum Answer {
    Waiting,
    Approved(Box<Certificate>),
    Refused,
}

struct Pending {
    id: String,
    key: Vec<u8>,
    name: String,
    code: String,
    expires: Instant,
    answer: Answer,
}

#[derive(Default)]
struct Pairing {
    /// Open while `bhai pair` keeps asking, until then.
    open_until: Option<Instant>,
    /// Requests taken since pairing opened.
    taken: usize,
    pending: Vec<Pending>,
}

/// The machine's side: pairing while `bhai pair` runs, and the e2e channels.
pub struct Host {
    home: PathBuf,
    /// The relay origin the daemon's link is up to: what phones sign.
    origin: Mutex<Option<String>>,
    pairing: Mutex<Pairing>,
    /// Open channels by id.
    channels: Mutex<HashMap<Vec<u8>, Channel>>,
    /// Hello signatures already taken, until they are too old to pass anyway.
    hellos: Mutex<HashMap<Vec<u8>, Instant>>,
}

impl Host {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            origin: Mutex::new(None),
            pairing: Mutex::default(),
            channels: Mutex::default(),
            hellos: Mutex::default(),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn set_origin(&self, origin: Option<String>) {
        *lock(&self.origin) = origin;
    }

    pub fn origin(&self) -> Option<String> {
        lock(&self.origin).clone()
    }

    fn machine_key(&self) -> Result<SigningKey, Refusal> {
        crate::relay::Identity::load(&self.home.join(".bhai/control-key.pem"))
            .and_then(|identity| identity.signing_key())
            .map_err(|_| Refusal::MACHINE_KEY)
    }

    /// Open pairing for [`LEASE`] more, as `bhai pair` does each time it asks.
    pub fn open_pairing(&self) {
        let mut pairing = lock(&self.pairing);
        let now = Instant::now();
        if pairing.open_until.is_none_or(|until| until <= now) {
            pairing.taken = 0;
        }
        pairing.open_until = Some(now + LEASE);
    }

    pub fn close_pairing(&self) {
        let mut pairing = lock(&self.pairing);
        pairing.open_until = None;
        for pending in &mut pairing.pending {
            if matches!(pending.answer, Answer::Waiting) {
                pending.answer = Answer::Refused;
            }
        }
    }

    fn pairing_open(pairing: &Pairing) -> bool {
        pairing
            .open_until
            .is_some_and(|until| until > Instant::now())
    }

    /// `POST /pair` from the relay: check the phone's signature, and answer with this
    /// machine's nonce and signature; the request then waits for `bhai pair`.
    pub fn pair_request(&self, body: &[u8]) -> Result<Value, Refusal> {
        let request: PairRequest =
            serde_json::from_slice(body).map_err(|_| Refusal::BAD_REQUEST)?;
        let (Some(key), Some(nonce), Some(signature)) = (
            decode(&request.key, PUBLIC_LEN),
            decode(&request.nonce, NONCE_LEN),
            decode(&request.signature, SIGNATURE_LEN),
        ) else {
            return Err(Refusal::BAD_REQUEST);
        };
        if request.v != 1 || !plain_name(&request.name) {
            return Err(Refusal::BAD_REQUEST);
        }
        let origin = self.origin().ok_or(Refusal::NOT_LINKED)?;
        let machine = self.machine_key()?;
        let machine_key = machine.public();
        let id = machine_id(&machine_key);
        let message = pair_request_message(&origin, &id, &key, &request.name, &nonce);
        if !verify(&key, &message, &signature) {
            return Err(Refusal::BAD_SIGNATURE);
        }
        let mut pairing = lock(&self.pairing);
        let now = Instant::now();
        pairing.pending.retain(|p| p.expires > now);
        if !Self::pairing_open(&pairing) {
            return Err(Refusal::PAIRING_CLOSED);
        }
        let waiting = pairing
            .pending
            .iter()
            .filter(|p| matches!(p.answer, Answer::Waiting))
            .count();
        if waiting >= WAITING || pairing.taken >= PER_OPENING {
            return Err(Refusal::BUSY);
        }
        pairing.taken += 1;
        let pairing_id = uuid::Uuid::new_v4().to_string();
        let machine_nonce = random::<NONCE_LEN>();
        let offer = pair_offer_message(&origin, &id, &key, &nonce, &machine_nonce, &pairing_id);
        let signature = machine.sign(&offer).map_err(|_| Refusal::MACHINE_KEY)?;
        let code = pair_code(&machine_key, &key, &nonce, &machine_nonce);
        let expires = now + PAIR_TTL;
        pairing.pending.push(Pending {
            id: pairing_id.clone(),
            key,
            name: request.name,
            code,
            expires,
            answer: Answer::Waiting,
        });
        Ok(json!({
            "pairing": pairing_id,
            "nonce": B64.encode(machine_nonce),
            "signature": B64.encode(signature),
            "expires": crate::e2e::now() + PAIR_TTL.as_secs(),
        }))
    }

    /// `GET /pair/{id}` from the relay: the answer once there is one, waiting up to
    /// `wait` for it.
    pub async fn pair_result(&self, id: &str, wait: Duration) -> Result<(u16, Value), Refusal> {
        let until = Instant::now() + wait;
        loop {
            {
                let pairing = lock(&self.pairing);
                let now = Instant::now();
                let found = pairing
                    .pending
                    .iter()
                    .find(|p| p.id == id && p.expires > now);
                match found.map(|p| &p.answer) {
                    None => return Err(Refusal::UNKNOWN_PAIRING),
                    Some(Answer::Approved(certificate)) => {
                        return Ok((
                            200,
                            json!({"status": "approved", "certificate": certificate}),
                        ));
                    }
                    Some(Answer::Refused) => return Ok((403, json!({"status": "refused"}))),
                    Some(Answer::Waiting) if Instant::now() >= until => {
                        return Ok((202, json!({"status": "waiting"})));
                    }
                    Some(Answer::Waiting) => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// What waits for `bhai pair`'s answer, waiting up to `wait` for something to. Keeps
    /// pairing open.
    pub async fn waiting(&self, wait: Duration) -> Value {
        let until = Instant::now() + wait;
        loop {
            self.open_pairing();
            let rows: Vec<Value> = {
                let pairing = lock(&self.pairing);
                let now = Instant::now();
                pairing
                    .pending
                    .iter()
                    .filter(|p| p.expires > now && matches!(p.answer, Answer::Waiting))
                    .map(|p| {
                        json!({
                            "pairing": p.id,
                            "name": p.name,
                            "device": device_id(&p.key),
                            "code": p.code,
                        })
                    })
                    .collect()
            };
            if !rows.is_empty() || Instant::now() >= until {
                return json!({ "requests": rows });
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// `bhai pair`'s answer to request `id`: approving records the device in
    /// devices.json and certifies it.
    pub fn decide(&self, id: &str, approve: bool) -> Result<Value, Refusal> {
        let mut pairing = lock(&self.pairing);
        let now = Instant::now();
        let Some(pending) = pairing
            .pending
            .iter_mut()
            .find(|p| p.id == id && p.expires > now && matches!(p.answer, Answer::Waiting))
        else {
            return Err(Refusal::UNKNOWN_PAIRING);
        };
        if !approve {
            pending.answer = Answer::Refused;
            return Ok(json!({ "refused": true }));
        }
        let machine = self.machine_key()?;
        let created = crate::e2e::now();
        let certificate = Certificate::issue(&machine, &pending.key, &pending.name, created)
            .map_err(|_| Refusal::MACHINE_KEY)?;
        let mut listed = devices(&self.home).map_err(|_| Refusal::MACHINE_KEY)?;
        listed.retain(|d| d.id != certificate.device);
        let device = Device {
            id: certificate.device.clone(),
            name: pending.name.clone(),
            key: certificate.key.clone(),
            created,
            revoked: None,
        };
        listed.push(device.clone());
        save_devices(&self.home, &listed).map_err(|_| Refusal::MACHINE_KEY)?;
        pending.answer = Answer::Approved(Box::new(certificate));
        Ok(json!({ "device": device }))
    }
}

impl Host {
    /// `POST /e2e` from the relay: a hello opens a channel, a frame is opened, answered
    /// by `answer` with the id of the device that sent it, and sealed back. A refusal is
    /// answered in the clear, as a status and `{"error", "code"}`.
    pub async fn e2e<F, Fut>(&self, body: &[u8], answer: F) -> (u16, Vec<u8>)
    where
        F: FnOnce(Request, String) -> Fut,
        Fut: std::future::Future<Output = Reply>,
    {
        let refused = |refusal: Refusal| (refusal.status, refusal.body().to_string().into_bytes());
        let Ok(envelope) = serde_json::from_slice::<Envelope>(body) else {
            return refused(Refusal::BAD_REQUEST);
        };
        match envelope {
            Envelope::Hello {
                v: 1,
                certificate,
                ephemeral,
                time,
                signature,
            } => match self.hello(&certificate, &ephemeral, time, &signature) {
                Ok(accept) => (200, accept.to_string().into_bytes()),
                Err(refusal) => refused(refusal),
            },
            Envelope::Frame {
                v: 1,
                channel,
                counter,
                ciphertext,
            } => {
                let (Some(channel), Ok(sealed)) = (decode(&channel, 16), B64.decode(&ciphertext))
                else {
                    return refused(Refusal::BAD_REQUEST);
                };
                let (keys, plain, device) = match self.receive(&channel, counter, &sealed) {
                    Ok(opened) => opened,
                    Err(refusal) => return refused(refusal),
                };
                let reply = match serde_json::from_slice::<Request>(&plain) {
                    Ok(request) => answer(request, device).await,
                    Err(_) => Reply {
                        id: String::new(),
                        status: 400,
                        body: B64.encode(Refusal::BAD_REQUEST.body().to_string()),
                        content_type: "application/json".into(),
                    },
                };
                let mut plain = serde_json::to_vec(&reply).unwrap_or_default();
                if plain.len() > REPLY_LIMIT {
                    let too_large = json!({"error": "the answer is too large to send end to end"});
                    plain = serde_json::to_vec(&Reply {
                        status: 413,
                        body: B64.encode(too_large.to_string()),
                        content_type: "application/json".into(),
                        ..reply
                    })
                    .unwrap_or_default();
                }
                let sealed = seal(
                    &keys.machine_to_phone,
                    &channel,
                    Side::Machine,
                    counter,
                    &plain,
                );
                let frame = json!({
                    "type": "frame",
                    "v": 1,
                    "channel": B64.encode(&channel),
                    "counter": counter,
                    "ciphertext": B64.encode(sealed),
                });
                (200, frame.to_string().into_bytes())
            }
            _ => refused(Refusal::BAD_REQUEST),
        }
    }

    fn hello(
        &self,
        certificate: &Certificate,
        ephemeral: &str,
        time: u64,
        signature: &str,
    ) -> Result<Value, Refusal> {
        let (Some(phone_ephemeral), Some(signature)) = (
            decode(ephemeral, PUBLIC_LEN),
            decode(signature, SIGNATURE_LEN),
        ) else {
            return Err(Refusal::BAD_REQUEST);
        };
        let origin = self.origin().ok_or(Refusal::NOT_LINKED)?;
        let machine = self.machine_key()?;
        let machine_key = machine.public();
        let id = machine_id(&machine_key);
        let device_key = certificate.verify().ok_or(Refusal::BAD_SIGNATURE)?;
        if certificate.machine != id {
            return Err(Refusal::WRONG_MACHINE);
        }
        admitted(&self.home, &certificate.device, &device_key)?;
        if now().abs_diff(time) > SKEW {
            return Err(Refusal::STALE);
        }
        let hello = hello_message(&origin, &id, &certificate.device, &phone_ephemeral, time);
        if !verify(&device_key, &hello, &signature) {
            return Err(Refusal::BAD_SIGNATURE);
        }
        {
            let mut hellos = lock(&self.hellos);
            let now = Instant::now();
            hellos.retain(|_, expires| *expires > now);
            if hellos.contains_key(&signature) {
                return Err(Refusal::REPLAY);
            }
            if hellos.len() >= CHANNELS * 4 {
                return Err(Refusal::BUSY);
            }
            hellos.insert(signature, now + Duration::from_secs(2 * SKEW));
        }
        let ephemeral = Ephemeral::generate().map_err(|_| Refusal::MACHINE_KEY)?;
        let machine_ephemeral = ephemeral.public();
        let channel = random::<16>().to_vec();
        let accepted_at = now();
        let accept = accept_message(
            &origin,
            &id,
            &certificate.device,
            &phone_ephemeral,
            &machine_ephemeral,
            &channel,
            accepted_at,
        );
        let accept_signature = machine.sign(&accept).map_err(|_| Refusal::MACHINE_KEY)?;
        let shared = ephemeral
            .agree(&phone_ephemeral)
            .map_err(|_| Refusal::BAD_REQUEST)?;
        let keys = keys(&shared, &hello, &accept);
        {
            let mut channels = lock(&self.channels);
            let now = Instant::now();
            channels.retain(|_, c| !c.lapsed(now));
            // Past a cap the device's oldest channel goes, then anyone's.
            for (cap, device) in [
                (CHANNELS_PER_DEVICE, Some(&certificate.device)),
                (CHANNELS, None),
            ] {
                while channels
                    .values()
                    .filter(|c| device.is_none_or(|d| c.device == *d))
                    .count()
                    >= cap
                {
                    let Some(oldest) = channels
                        .iter()
                        .filter(|(_, c)| device.is_none_or(|d| c.device == *d))
                        .min_by_key(|(_, c)| c.opened)
                        .map(|(id, _)| id.clone())
                    else {
                        break;
                    };
                    channels.remove(&oldest);
                }
            }
            channels.insert(
                channel.clone(),
                Channel {
                    device: certificate.device.clone(),
                    key: device_key,
                    keys,
                    window: Window::default(),
                    opened: now,
                    used: now,
                },
            );
        }
        Ok(json!({
            "type": "accept",
            "v": 1,
            "channel": B64.encode(&channel),
            "ephemeral": B64.encode(&machine_ephemeral),
            "time": accepted_at,
            "signature": B64.encode(accept_signature),
        }))
    }

    /// Open frame `counter` of `channel`: the device must still be paired, the counter
    /// new, and the frame must decrypt. Answers the channel's keys, the plaintext and the
    /// device's id.
    fn receive(
        &self,
        channel: &[u8],
        counter: u64,
        sealed: &[u8],
    ) -> Result<(Keys, Vec<u8>, String), Refusal> {
        let (device, key) = {
            let mut channels = lock(&self.channels);
            let now = Instant::now();
            match channels.get(channel) {
                Some(open) if !open.lapsed(now) => (open.device.clone(), open.key.clone()),
                Some(_) => {
                    channels.remove(channel);
                    return Err(Refusal::UNKNOWN_CHANNEL);
                }
                None => return Err(Refusal::UNKNOWN_CHANNEL),
            }
        };
        if let Err(refusal) = admitted(&self.home, &device, &key) {
            lock(&self.channels).remove(channel);
            return Err(refusal);
        }
        let mut channels = lock(&self.channels);
        let entry = channels.get_mut(channel).ok_or(Refusal::UNKNOWN_CHANNEL)?;
        if !entry.window.fresh(counter) {
            return Err(Refusal::REPLAY);
        }
        let plain = open(
            &entry.keys.phone_to_machine,
            channel,
            Side::Phone,
            counter,
            sealed,
        )
        .ok_or(Refusal::BAD_FRAME)?;
        entry.window.take(counter);
        entry.used = Instant::now();
        Ok((entry.keys, plain, device))
    }
}

/// What `bhai pair` shows and the phone scans: the relay, the machine's id and public
/// key, and its name. No secret.
pub fn pair_link(relay: &str, machine_key: &[u8], name: &str) -> String {
    let encode = |value: &str| -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    };
    format!(
        "bhai://pair?v=2&relay={}&machine={}&key={}&name={}",
        encode(relay),
        machine_id(machine_key),
        B64.encode(machine_key),
        encode(name)
    )
}

/// The phone's half of pairing, for tests and as the reference the wire spec describes.
pub mod phone {
    use super::*;

    /// A pairing request signed by `device` for `machine` at `origin`.
    pub fn pair_request(
        device: &SigningKey,
        origin: &str,
        machine: &str,
        name: &str,
        nonce: &[u8; NONCE_LEN],
    ) -> Result<Value> {
        let key = device.public();
        let signature = device.sign(&pair_request_message(origin, machine, &key, name, nonce))?;
        Ok(json!({
            "v": 1,
            "key": B64.encode(&key),
            "name": name,
            "nonce": B64.encode(nonce),
            "signature": B64.encode(signature),
        }))
    }

    /// Check the machine's answer to a pairing request against the key from the pair
    /// link, and give the code to show.
    pub fn pair_code_of(
        offer: &Value,
        device: &SigningKey,
        origin: &str,
        machine_key: &[u8],
        nonce: &[u8; NONCE_LEN],
    ) -> Result<String> {
        let text = |key: &str| offer[key].as_str().context("incomplete pairing offer");
        let pairing = text("pairing")?;
        let machine_nonce = decode(text("nonce")?, NONCE_LEN).context("bad machine nonce")?;
        let signature = decode(text("signature")?, SIGNATURE_LEN).context("bad signature")?;
        let key = device.public();
        let message = pair_offer_message(
            origin,
            &machine_id(machine_key),
            &key,
            nonce,
            &machine_nonce,
            pairing,
        );
        if !verify(machine_key, &message, &signature) {
            bail!("the pairing offer is not signed by the machine in the pair link");
        }
        Ok(pair_code(machine_key, &key, nonce, &machine_nonce))
    }
}

/// The phone's half of a channel, for tests and as the reference the wire spec
/// describes.
pub struct PhoneChannel {
    pub id: Vec<u8>,
    pub keys: Keys,
    counter: u64,
}

impl PhoneChannel {
    /// A hello from `device` for its certificate's machine at `origin`: the envelope and
    /// the signed message, which [`PhoneChannel::accept`] needs.
    pub fn hello(
        device: &SigningKey,
        certificate: &Certificate,
        origin: &str,
        ephemeral: &Ephemeral,
        time: u64,
    ) -> Result<(Value, Vec<u8>)> {
        let message = hello_message(
            origin,
            &certificate.machine,
            &certificate.device,
            &ephemeral.public(),
            time,
        );
        let signature = device.sign(&message)?;
        let envelope = json!({
            "type": "hello",
            "v": 1,
            "certificate": certificate,
            "ephemeral": B64.encode(ephemeral.public()),
            "time": time,
            "signature": B64.encode(signature),
        });
        Ok((envelope, message))
    }

    /// The channel the machine's accept opens, once its signature checks out against
    /// the machine key in the certificate.
    pub fn accept(
        accept: &Value,
        hello: &[u8],
        ephemeral: &Ephemeral,
        certificate: &Certificate,
        origin: &str,
    ) -> Result<Self> {
        let Ok(Envelope::Accept {
            v: 1,
            channel,
            ephemeral: theirs,
            time,
            signature,
        }) = serde_json::from_value::<Envelope>(accept.clone())
        else {
            bail!("not an accept: {accept}");
        };
        let channel = decode(&channel, 16).context("bad channel id")?;
        let theirs = decode(&theirs, PUBLIC_LEN).context("bad machine key")?;
        let signature = decode(&signature, SIGNATURE_LEN).context("bad signature")?;
        let machine_key =
            decode(&certificate.machine_key, PUBLIC_LEN).context("bad certificate")?;
        let message = accept_message(
            origin,
            &certificate.machine,
            &certificate.device,
            &ephemeral.public(),
            &theirs,
            &channel,
            time,
        );
        if !verify(&machine_key, &message, &signature) {
            bail!("the accept is not signed by the machine");
        }
        let shared = ephemeral.agree(&theirs)?;
        Ok(Self {
            id: channel,
            keys: keys(&shared, hello, &message),
            counter: 0,
        })
    }

    /// Seal `request` under the next counter: the counter and the envelope.
    pub fn seal(&mut self, request: &Request) -> Result<(u64, Value)> {
        self.counter += 1;
        let plain = serde_json::to_vec(request)?;
        let sealed = seal(
            &self.keys.phone_to_machine,
            &self.id,
            Side::Phone,
            self.counter,
            &plain,
        );
        let envelope = json!({
            "type": "frame",
            "v": 1,
            "channel": B64.encode(&self.id),
            "counter": self.counter,
            "ciphertext": B64.encode(sealed),
        });
        Ok((self.counter, envelope))
    }

    /// Open the machine's answer to the frame sealed under `counter`.
    pub fn open(&self, counter: u64, answer: &Value) -> Result<Reply> {
        let Ok(Envelope::Frame {
            v: 1,
            channel,
            counter: theirs,
            ciphertext,
        }) = serde_json::from_value::<Envelope>(answer.clone())
        else {
            bail!("not a frame: {answer}");
        };
        if theirs != counter || decode(&channel, 16).as_deref() != Some(&self.id[..]) {
            bail!("the answer is for another frame");
        }
        let sealed = B64.decode(ciphertext)?;
        let plain = open(
            &self.keys.machine_to_phone,
            &self.id,
            Side::Machine,
            counter,
            &sealed,
        )
        .context("the answer does not decrypt")?;
        Ok(serde_json::from_slice(&plain)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home(PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn home() -> Home {
        let dir = PathBuf::from("/private/tmp").join(format!("bhai-e2e-{}", crate::server::mint()));
        std::fs::create_dir_all(dir.join(".bhai")).unwrap();
        Home(dir)
    }

    #[test]
    fn fields_are_length_prefixed() {
        assert_eq!(fields(&[b"ab", b""]), [0, 0, 0, 2, b'a', b'b', 0, 0, 0, 0]);
        assert_ne!(fields(&[b"ab", b"c"]), fields(&[b"a", b"bc"]));
    }

    #[test]
    fn signatures_verify_only_for_their_key_and_message() {
        let key = SigningKey::generate().unwrap();
        let other = SigningKey::generate().unwrap();
        let signature = key.sign(b"message").unwrap();
        assert_eq!(signature.len(), SIGNATURE_LEN);
        assert!(verify(&key.public(), b"message", &signature));
        assert!(!verify(&key.public(), b"messagf", &signature));
        assert!(!verify(&other.public(), b"message", &signature));
        let mut broken = signature.clone();
        broken[10] ^= 1;
        assert!(!verify(&key.public(), b"message", &broken));
        assert!(!verify(&key.public(), b"message", &signature[..63]));
    }

    #[test]
    fn a_certificate_holds_only_as_the_machine_signed_it() {
        let machine = SigningKey::generate().unwrap();
        let device = SigningKey::generate().unwrap();
        let certificate =
            Certificate::issue(&machine, &device.public(), "phone", 1_700_000_000).unwrap();
        assert_eq!(certificate.verify(), Some(device.public()));
        assert_eq!(certificate.machine, machine_id(&machine.public()));
        // Another device's key, a forged machine, or a changed date breaks it.
        let mut changed = certificate.clone();
        changed.key = B64.encode(SigningKey::generate().unwrap().public());
        assert_eq!(changed.verify(), None);
        let impostor = SigningKey::generate().unwrap();
        let mut forged = Certificate::issue(&impostor, &device.public(), "phone", 1).unwrap();
        forged.machine = certificate.machine.clone();
        forged.machine_key = certificate.machine_key.clone();
        assert_eq!(forged.verify(), None, "signed by another machine");
        let mut later = certificate;
        later.created += 1;
        assert_eq!(later.verify(), None);
    }

    fn linked(home: &Home) -> (Host, SigningKey) {
        let identity = crate::relay::Identity::load(&home.0.join(".bhai/control-key.pem")).unwrap();
        let host = Host::new(home.0.clone());
        host.set_origin(Some("https://relay.example".into()));
        (host, identity.signing_key().unwrap())
    }

    #[tokio::test]
    async fn pairing_waits_for_bhai_pair_and_records_the_device() {
        let home = home();
        let (host, machine) = linked(&home);
        let machine_key = machine.public();
        let id = machine_id(&machine_key);
        let device = SigningKey::generate().unwrap();
        let nonce = random::<NONCE_LEN>();
        let request =
            phone::pair_request(&device, "https://relay.example", &id, "Pixel", &nonce).unwrap();
        let body = request.to_string();
        // Closed until bhai pair asks.
        assert_eq!(
            host.pair_request(body.as_bytes()).unwrap_err(),
            Refusal::PAIRING_CLOSED
        );
        host.open_pairing();
        let offer = host.pair_request(body.as_bytes()).unwrap();
        let code = phone::pair_code_of(
            &offer,
            &device,
            "https://relay.example",
            &machine_key,
            &nonce,
        )
        .unwrap();
        assert_eq!(code.len(), 6);
        let waiting = host.waiting(Duration::ZERO).await;
        let row = &waiting["requests"][0];
        assert_eq!(row["code"], code.as_str());
        assert_eq!(row["name"], "Pixel");
        let pairing = offer["pairing"].as_str().unwrap();
        let (status, _) = host.pair_result(pairing, Duration::ZERO).await.unwrap();
        assert_eq!(status, 202);
        host.decide(pairing, true).unwrap();
        let (status, answer) = host.pair_result(pairing, Duration::ZERO).await.unwrap();
        assert_eq!(status, 200);
        let certificate: Certificate =
            serde_json::from_value(answer["certificate"].clone()).unwrap();
        assert_eq!(certificate.verify(), Some(device.public()));
        assert!(admitted(&home.0, &certificate.device, &device.public()).is_ok());
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(devices_path(&home.0))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // Revoked by name, it is refused from then on.
        revoke(&home.0, "Pixel").unwrap();
        assert_eq!(
            admitted(&home.0, &certificate.device, &device.public()),
            Err(Refusal::REVOKED)
        );
        assert!(revoke(&home.0, "Pixel").is_err(), "already revoked");
    }

    #[tokio::test]
    async fn pairing_refuses_forgeries_other_machines_refusals_and_expiry() {
        let home = home();
        let (host, machine) = linked(&home);
        let id = machine_id(&machine.public());
        host.open_pairing();
        let device = SigningKey::generate().unwrap();
        let nonce = random::<NONCE_LEN>();
        // Signed for another machine, or another relay, or by another key.
        for (origin, machine) in [
            ("https://relay.example", "0".repeat(64)),
            ("https://evil.example", id.clone()),
        ] {
            let request = phone::pair_request(&device, origin, &machine, "x", &nonce).unwrap();
            assert_eq!(
                host.pair_request(request.to_string().as_bytes())
                    .unwrap_err(),
                Refusal::BAD_SIGNATURE
            );
        }
        let mut forged =
            phone::pair_request(&device, "https://relay.example", &id, "x", &nonce).unwrap();
        forged["key"] = json!(B64.encode(SigningKey::generate().unwrap().public()));
        assert_eq!(
            host.pair_request(forged.to_string().as_bytes())
                .unwrap_err(),
            Refusal::BAD_SIGNATURE
        );
        let mut nameless =
            phone::pair_request(&device, "https://relay.example", &id, "x", &nonce).unwrap();
        nameless["name"] = json!("a\u{7}b");
        assert_eq!(
            host.pair_request(nameless.to_string().as_bytes())
                .unwrap_err(),
            Refusal::BAD_REQUEST
        );
        // The offer is not good with another machine's key from a doctored pair link.
        let request =
            phone::pair_request(&device, "https://relay.example", &id, "x", &nonce).unwrap();
        let offer = host.pair_request(request.to_string().as_bytes()).unwrap();
        let other = SigningKey::generate().unwrap();
        assert!(
            phone::pair_code_of(
                &offer,
                &device,
                "https://relay.example",
                &other.public(),
                &nonce
            )
            .is_err()
        );
        // Refused on the machine: the phone hears so, and nothing is recorded.
        let pairing = offer["pairing"].as_str().unwrap().to_string();
        host.decide(&pairing, false).unwrap();
        let (status, _) = host.pair_result(&pairing, Duration::ZERO).await.unwrap();
        assert_eq!(status, 403);
        assert!(devices(&home.0).unwrap().is_empty());
        assert_eq!(
            host.decide(&pairing, true).unwrap_err(),
            Refusal::UNKNOWN_PAIRING
        );
        // Expired: gone for both sides.
        let offer = host.pair_request(request.to_string().as_bytes()).unwrap();
        let pairing = offer["pairing"].as_str().unwrap().to_string();
        lock(&host.pairing)
            .pending
            .iter_mut()
            .for_each(|p| p.expires = Instant::now());
        assert_eq!(
            host.pair_result(&pairing, Duration::ZERO)
                .await
                .unwrap_err(),
            Refusal::UNKNOWN_PAIRING
        );
        assert_eq!(
            host.decide(&pairing, true).unwrap_err(),
            Refusal::UNKNOWN_PAIRING
        );
        // At most four wait at once.
        for _ in 0..WAITING {
            host.pair_request(request.to_string().as_bytes()).unwrap();
        }
        assert_eq!(
            host.pair_request(request.to_string().as_bytes())
                .unwrap_err(),
            Refusal::BUSY
        );
        // Closing pairing refuses what still waits.
        host.close_pairing();
        assert_eq!(
            host.pair_request(request.to_string().as_bytes())
                .unwrap_err(),
            Refusal::PAIRING_CLOSED
        );
    }

    /// A linked machine with `device` paired: the host, the device's certificate.
    fn paired(home: &Home, device: &SigningKey) -> (Host, Certificate) {
        let (host, machine) = linked(home);
        let certificate = Certificate::issue(&machine, &device.public(), "phone", now()).unwrap();
        let listed = Device {
            id: certificate.device.clone(),
            name: "phone".into(),
            key: certificate.key.clone(),
            created: certificate.created,
            revoked: None,
        };
        save_devices(&home.0, &[listed]).unwrap();
        (host, certificate)
    }

    const ORIGIN: &str = "https://relay.example";

    async fn echo(request: Request, _device: String) -> Reply {
        Reply {
            id: request.id.clone(),
            status: 200,
            body: B64.encode(serde_json::to_vec(&request).unwrap()),
            content_type: "application/json".into(),
        }
    }

    async fn send(host: &Host, envelope: &Value) -> (u16, Value) {
        let (status, body) = host.e2e(envelope.to_string().as_bytes(), echo).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn handshake(
        host: &Host,
        device: &SigningKey,
        certificate: &Certificate,
    ) -> PhoneChannel {
        let ephemeral = Ephemeral::generate().unwrap();
        let (hello, message) =
            PhoneChannel::hello(device, certificate, ORIGIN, &ephemeral, now()).unwrap();
        let (status, accept) = send(host, &hello).await;
        assert_eq!(status, 200, "{accept}");
        PhoneChannel::accept(&accept, &message, &ephemeral, certificate, ORIGIN).unwrap()
    }

    #[tokio::test]
    async fn a_channel_carries_requests_both_ways_sealed() {
        let home = home();
        let device = SigningKey::generate().unwrap();
        let (host, certificate) = paired(&home, &device);
        let mut channel = handshake(&host, &device, &certificate).await;
        let request = Request::new(
            "POST",
            "/sessions/new",
            br#"{"folder":"~/w","prompt":"secret marker"}"#,
        );
        let (counter, frame) = channel.seal(&request).unwrap();
        assert!(!frame.to_string().contains("secret marker"));
        assert!(!frame.to_string().contains("sessions/new"));
        let (status, answer) = send(&host, &frame).await;
        assert_eq!(status, 200, "{answer}");
        let reply = channel.open(counter, &answer).unwrap();
        assert_eq!(reply.id, request.id);
        let echoed: Request = serde_json::from_slice(&reply.bytes()).unwrap();
        assert_eq!(echoed, request);
        // The machine's answer does not open as the phone's, or under another counter.
        assert!(channel.open(counter + 1, &answer).is_err());
    }

    #[tokio::test]
    async fn a_replayed_counter_or_hello_is_refused_and_late_counters_within_the_window_pass() {
        let home = home();
        let device = SigningKey::generate().unwrap();
        let (host, certificate) = paired(&home, &device);
        let ephemeral = Ephemeral::generate().unwrap();
        let (hello, message) =
            PhoneChannel::hello(&device, &certificate, ORIGIN, &ephemeral, now()).unwrap();
        let (_, accept) = send(&host, &hello).await;
        let (status, again) = send(&host, &hello).await;
        assert_eq!((status, again["code"].as_str()), (409, Some("replay")));
        let mut channel =
            PhoneChannel::accept(&accept, &message, &ephemeral, &certificate, ORIGIN).unwrap();
        let frames: Vec<(u64, Value)> = (0..3)
            .map(|_| {
                channel
                    .seal(&Request::new("GET", "/sessions", b""))
                    .unwrap()
            })
            .collect();
        // 3 then 1 (late but new), then 1 again and 3 again (replays).
        assert_eq!(send(&host, &frames[2].1).await.0, 200);
        assert_eq!(send(&host, &frames[0].1).await.0, 200);
        for replayed in [&frames[0].1, &frames[2].1] {
            let (status, why) = send(&host, replayed).await;
            assert_eq!((status, why["code"].as_str()), (409, Some("replay")));
        }
        assert_eq!(send(&host, &frames[1].1).await.0, 200);
        // A counter that fell out of the window behind the highest is refused.
        for _ in 0..WINDOW {
            channel
                .seal(&Request::new("GET", "/sessions", b""))
                .unwrap();
        }
        let (_, ahead) = channel
            .seal(&Request::new("GET", "/sessions", b""))
            .unwrap();
        assert_eq!(send(&host, &ahead).await.0, 200);
        let mut window = Window::default();
        window.take(100);
        assert!(
            !window.fresh(100) && !window.fresh(100 - WINDOW) && window.fresh(100 - WINDOW + 1)
        );
        assert!(!window.fresh(0));
    }

    #[tokio::test]
    async fn a_failing_signature_a_wrong_machine_or_a_stale_hello_opens_nothing() {
        let home = home();
        let device = SigningKey::generate().unwrap();
        let (host, certificate) = paired(&home, &device);
        let ephemeral = Ephemeral::generate().unwrap();
        let code = |answer: &(u16, Value)| {
            (
                answer.0,
                answer.1["code"].as_str().unwrap_or_default().to_string(),
            )
        };

        // Signed by another key than the certified one.
        let other = SigningKey::generate().unwrap();
        let (hello, _) =
            PhoneChannel::hello(&other, &certificate, ORIGIN, &ephemeral, now()).unwrap();
        assert_eq!(
            code(&send(&host, &hello).await),
            (401, "bad_signature".into())
        );
        // A broken signature byte.
        let (mut hello, _) =
            PhoneChannel::hello(&device, &certificate, ORIGIN, &ephemeral, now()).unwrap();
        let mut signature = B64.decode(hello["signature"].as_str().unwrap()).unwrap();
        signature[5] ^= 1;
        hello["signature"] = json!(B64.encode(signature));
        assert_eq!(
            code(&send(&host, &hello).await),
            (401, "bad_signature".into())
        );
        // Signed for another relay.
        let (hello, _) = PhoneChannel::hello(
            &device,
            &certificate,
            "https://evil.example",
            &ephemeral,
            now(),
        )
        .unwrap();
        assert_eq!(
            code(&send(&host, &hello).await),
            (401, "bad_signature".into())
        );
        // A certificate from another machine.
        let elsewhere = SigningKey::generate().unwrap();
        let foreign = Certificate::issue(&elsewhere, &device.public(), "phone", now()).unwrap();
        let (hello, _) = PhoneChannel::hello(&device, &foreign, ORIGIN, &ephemeral, now()).unwrap();
        assert_eq!(
            code(&send(&host, &hello).await),
            (401, "wrong_machine".into())
        );
        // Too old, or from the future.
        for time in [now() - SKEW - 10, now() + SKEW + 10] {
            let (hello, _) =
                PhoneChannel::hello(&device, &certificate, ORIGIN, &ephemeral, time).unwrap();
            assert_eq!(code(&send(&host, &hello).await), (401, "stale".into()));
        }
        // Garbage, and a frame for a channel that was never opened.
        let (status, _) = host.e2e(b"not json", echo).await;
        assert_eq!(status, 400);
        let stray = json!({"type":"frame","v":1,"channel":B64.encode([7u8; 16]),"counter":1,"ciphertext":"AAAA"});
        assert_eq!(
            code(&send(&host, &stray).await),
            (404, "unknown_channel".into())
        );
        // A frame that does not decrypt does not use up its counter.
        let mut channel = handshake(&host, &device, &certificate).await;
        let (_, mut frame) = channel
            .seal(&Request::new("GET", "/sessions", b""))
            .unwrap();
        let good = frame.clone();
        let mut sealed = B64.decode(frame["ciphertext"].as_str().unwrap()).unwrap();
        sealed[0] ^= 1;
        frame["ciphertext"] = json!(B64.encode(sealed));
        assert_eq!(code(&send(&host, &frame).await), (400, "bad_frame".into()));
        assert_eq!(send(&host, &good).await.0, 200);
    }

    #[tokio::test]
    async fn a_revoked_or_unpaired_device_is_refused_at_hello_and_on_open_channels() {
        let home = home();
        let device = SigningKey::generate().unwrap();
        let (host, certificate) = paired(&home, &device);
        let mut channel = handshake(&host, &device, &certificate).await;
        let (_, before) = channel
            .seal(&Request::new("GET", "/sessions", b""))
            .unwrap();
        assert_eq!(send(&host, &before).await.0, 200);
        revoke(&home.0, &certificate.device[..8]).unwrap();
        let (_, after) = channel
            .seal(&Request::new("GET", "/sessions", b""))
            .unwrap();
        let (status, why) = send(&host, &after).await;
        assert_eq!((status, why["code"].as_str()), (403, Some("revoked")));
        // The channel is gone, and a new hello is refused too.
        let (_, next) = channel
            .seal(&Request::new("GET", "/sessions", b""))
            .unwrap();
        assert_eq!(send(&host, &next).await.0, 404);
        let ephemeral = Ephemeral::generate().unwrap();
        let (hello, _) =
            PhoneChannel::hello(&device, &certificate, ORIGIN, &ephemeral, now()).unwrap();
        let (status, why) = send(&host, &hello).await;
        assert_eq!((status, why["code"].as_str()), (403, Some("revoked")));
        // A certificate the machine issued but never recorded is not paired.
        let (_, machine) = linked(&home);
        let stranger = SigningKey::generate().unwrap();
        let unlisted = Certificate::issue(&machine, &stranger.public(), "x", now()).unwrap();
        let (hello, _) =
            PhoneChannel::hello(&stranger, &unlisted, ORIGIN, &ephemeral, now()).unwrap();
        let (status, why) = send(&host, &hello).await;
        assert_eq!(
            (status, why["code"].as_str()),
            (403, Some("unknown_device"))
        );
    }

    /// tests/vectors/e2e.json, what the phone checks its implementation against. Run
    /// with BHAI_WRITE_VECTORS=1 to write it; otherwise every deterministic value in the
    /// file must equal what this computes, and every signature in it must verify.
    #[test]
    fn test_vectors_match_the_file() {
        let computed = vectors();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/e2e.json");
        if std::env::var_os("BHAI_WRITE_VECTORS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                serde_json::to_string_pretty(&computed).unwrap() + "\n",
            )
            .unwrap();
        }
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        fn compare(stored: &Value, computed: &Value, at: &str) {
            match (stored, computed) {
                (Value::Object(a), Value::Object(b)) => {
                    assert_eq!(
                        a.keys().collect::<Vec<_>>(),
                        b.keys().collect::<Vec<_>>(),
                        "keys at {at}"
                    );
                    for (key, value) in a {
                        // ECDSA signatures are randomised: checked by verifying instead.
                        if key.ends_with("signature") {
                            continue;
                        }
                        compare(value, &b[key], &format!("{at}.{key}"));
                    }
                }
                (Value::Array(a), Value::Array(b)) => {
                    assert_eq!(a.len(), b.len(), "length at {at}");
                    for (i, (x, y)) in a.iter().zip(b).enumerate() {
                        compare(x, y, &format!("{at}[{i}]"));
                    }
                }
                _ => assert_eq!(stored, computed, "at {at}"),
            }
        }
        compare(&stored, &computed, "");
        let bytes = |v: &Value| unhex(v.as_str().unwrap());
        let machine = bytes(&stored["machine"]["public"]);
        let device = bytes(&stored["device"]["public"]);
        for (key, message, signature) in [
            (
                &device,
                &stored["pairing"]["request_message"],
                &stored["pairing"]["request_signature"],
            ),
            (
                &machine,
                &stored["pairing"]["offer_message"],
                &stored["pairing"]["offer_signature"],
            ),
            (
                &machine,
                &stored["certificate"]["message"],
                &stored["certificate"]["signature"],
            ),
            (
                &device,
                &stored["handshake"]["hello_message"],
                &stored["handshake"]["hello_signature"],
            ),
            (
                &machine,
                &stored["handshake"]["accept_message"],
                &stored["handshake"]["accept_signature"],
            ),
        ] {
            assert!(verify(key, &bytes(message), &bytes(signature)), "{message}");
        }
        let login = stored["login"]["message"].as_str().unwrap();
        assert!(verify(
            &device,
            login.as_bytes(),
            &bytes(&stored["login"]["signature"])
        ));
        let certificate: Certificate =
            serde_json::from_value(stored["certificate"]["json"].clone()).unwrap();
        assert_eq!(certificate.verify(), Some(device));
    }

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Fixed keys, nonces, times and counters, and what each step makes of them.
    fn vectors() -> Value {
        let scalar = |byte: u8| -> Vec<u8> {
            let mut s = vec![byte; 32];
            s[0] = 0x01;
            s
        };
        let machine = SigningKey::from_scalar(&scalar(0x11)).unwrap();
        let device = SigningKey::from_scalar(&scalar(0x22)).unwrap();
        let phone_ephemeral = Ephemeral::from_scalar(&scalar(0x33)).unwrap();
        let machine_ephemeral = Ephemeral::from_scalar(&scalar(0x44)).unwrap();
        let (machine_key, device_key) = (machine.public(), device.public());
        let (machine, device_id) = (machine_id(&machine_key), device_id(&device_key));
        let origin = ORIGIN;
        let name = "Test Phone";
        let phone_nonce = [0xa1u8; 32];
        let machine_nonce = [0xb2u8; 32];
        let pairing = "6f1c2e3d-4b5a-4c6d-8e7f-001122334455";
        let created = 1_766_000_000u64;
        let request = pair_request_message(origin, &machine, &device_key, name, &phone_nonce);
        let offer = pair_offer_message(
            origin,
            &machine,
            &device_key,
            &phone_nonce,
            &machine_nonce,
            pairing,
        );
        let certificate_bytes = certificate_message(&machine, &device_id, &device_key, created);
        let machine_signer = SigningKey::from_scalar(&scalar(0x11)).unwrap();
        let device_signer = SigningKey::from_scalar(&scalar(0x22)).unwrap();
        let mut certificate =
            Certificate::issue(&machine_signer, &device_key, name, created).unwrap();
        let login_nonce = "0123456789abcdef0123456789abcdef";
        let login = format!("bhai-rc-v2\n{origin}\ndevice\n{login_nonce}");
        let (phone_time, machine_time) = (1_766_000_100u64, 1_766_000_101u64);
        let channel = unhex("00112233445566778899aabbccddeeff");
        let hello = hello_message(
            origin,
            &machine,
            &device_id,
            &phone_ephemeral.public(),
            phone_time,
        );
        let accept = accept_message(
            origin,
            &machine,
            &device_id,
            &phone_ephemeral.public(),
            &machine_ephemeral.public(),
            &channel,
            machine_time,
        );
        let shared = phone_ephemeral.agree(&machine_ephemeral.public()).unwrap();
        assert_eq!(
            shared,
            machine_ephemeral.agree(&phone_ephemeral.public()).unwrap()
        );
        let keys = keys(&shared, &hello, &accept);
        let request_plain = r#"{"id":"0b7c6c4e-8f61-4d0e-9a51-6f0f1c2d3e4f","method":"GET","path":"/sessions","body":"","content_type":"application/json"}"#;
        let reply_plain = r#"{"id":"0b7c6c4e-8f61-4d0e-9a51-6f0f1c2d3e4f","status":200,"body":"eyJzZXNzaW9ucyI6W119","content_type":"application/json"}"#;
        let frame = |side: Side, key: &[u8; 32], counter: u64, plain: &str| {
            let sealed = seal(key, &channel, side, counter, plain.as_bytes());
            assert_eq!(
                open(key, &channel, side, counter, &sealed).unwrap(),
                plain.as_bytes()
            );
            json!({
                "from": String::from_utf8_lossy(side.name()),
                "counter": counter,
                "nonce": hex(&frame_nonce(counter)),
                "aad": hex(&frame_aad(&channel, side, counter)),
                "plaintext": plain,
                "sealed": hex(&sealed),
                "envelope": {
                    "type": "frame", "v": 1, "channel": B64.encode(&channel),
                    "counter": counter, "ciphertext": B64.encode(&sealed),
                },
            })
        };
        let sign = |key: &SigningKey, message: &[u8]| hex(&key.sign(message).unwrap());
        // Fixed in the file: the signature is randomised, so it is not compared.
        certificate.signature = String::new();
        json!({
            "about": "bhai end-to-end remote control test vectors; see docs/remote-control.md. Byte strings are lowercase hex unless the key says b64 or the value is a JSON envelope; envelopes use base64url without padding. Signatures are randomised ECDSA (64-byte r||s): check that they verify, not that they match.",
            "origin": origin,
            "machine": {
                "private_scalar": hex(&scalar(0x11)),
                "public": hex(&machine_key),
                "public_b64": B64.encode(&machine_key),
                "id": machine,
            },
            "device": {
                "private_scalar": hex(&scalar(0x22)),
                "public": hex(&device_key),
                "public_b64": B64.encode(&device_key),
                "id": device_id,
                "name": name,
            },
            "pair_link": pair_link(origin, &machine_key, "mac mini"),
            "pairing": {
                "phone_nonce": hex(&phone_nonce),
                "machine_nonce": hex(&machine_nonce),
                "pairing": pairing,
                "request_message": hex(&request),
                "request_signature": sign(&device_signer, &request),
                "offer_message": hex(&offer),
                "offer_signature": sign(&machine_signer, &offer),
                "code": pair_code(&machine_key, &device_key, &phone_nonce, &machine_nonce),
            },
            "certificate": {
                "created": created,
                "message": hex(&certificate_bytes),
                "signature": sign(&machine_signer, &certificate_bytes),
                "json": {
                    "v": certificate.v, "machine": certificate.machine,
                    "machine_key": certificate.machine_key, "device": certificate.device,
                    "key": certificate.key, "name": certificate.name,
                    "created": certificate.created,
                    "signature": B64.encode(machine_signer.sign(&certificate_bytes).unwrap()),
                },
            },
            "login": {
                "nonce": login_nonce,
                "message": login,
                "signature": sign(&device_signer, login.as_bytes()),
            },
            "handshake": {
                "phone_time": phone_time,
                "machine_time": machine_time,
                "phone_ephemeral_scalar": hex(&scalar(0x33)),
                "phone_ephemeral_public": hex(&phone_ephemeral.public()),
                "machine_ephemeral_scalar": hex(&scalar(0x44)),
                "machine_ephemeral_public": hex(&machine_ephemeral.public()),
                "channel": hex(&channel),
                "hello_message": hex(&hello),
                "hello_signature": sign(&device_signer, &hello),
                "accept_message": hex(&accept),
                "accept_signature": sign(&machine_signer, &accept),
                "shared_secret": hex(&shared),
                "salt": hex(&salt(&hello, &accept)),
                "phone_to_machine_key": hex(&keys.phone_to_machine),
                "machine_to_phone_key": hex(&keys.machine_to_phone),
            },
            "frames": [
                frame(Side::Phone, &keys.phone_to_machine, 1, request_plain),
                frame(Side::Machine, &keys.machine_to_phone, 1, reply_plain),
            ],
        })
    }

    #[test]
    fn the_pair_link_carries_no_secret() {
        let machine = SigningKey::generate().unwrap();
        let link = pair_link("https://relay.example", &machine.public(), "my mac");
        assert!(link.starts_with("bhai://pair?v=2&relay=https%3A%2F%2Frelay.example&machine="));
        assert!(link.contains(&machine_id(&machine.public())));
        assert!(link.ends_with("&name=my+mac"));
    }
}
