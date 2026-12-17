//! End-to-end remote control: a phone's own key, paired on the machine by a short code,
//! and a signed handshake into AES-256-GCM frames that the relay carries without reading.
//! The wire format is written out in docs/remote-control.md and pinned by
//! tests/vectors/e2e.json; every byte layout here is the one that document gives.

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
}

impl Host {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            origin: Mutex::new(None),
            pairing: Mutex::default(),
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

    #[test]
    fn the_pair_link_carries_no_secret() {
        let machine = SigningKey::generate().unwrap();
        let link = pair_link("https://relay.example", &machine.public(), "my mac");
        assert!(link.starts_with("bhai://pair?v=2&relay=https%3A%2F%2Frelay.example&machine="));
        assert!(link.contains(&machine_id(&machine.public())));
        assert!(link.ends_with("&name=my+mac"));
    }
}
