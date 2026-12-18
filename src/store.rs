//! What the relay keeps across restarts: one JSON file per record under `--data`, and
//! memory only without it. Nothing here is session content: a device's push tokens, its
//! mode and its quiet hours.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Device records in all, and for one machine. Past either a new device is refused
/// rather than an old one dropped, so a flood cannot unregister anyone.
const DEVICES: usize = 4096;
const DEVICES_PER_MACHINE: usize = 64;
/// A machine id is 64 hex characters and a device id 32.
const MACHINE_LEN: usize = 64;
const DEVICE_LEN: usize = 32;
/// A device token is hex: 64 characters today, longer for a Live Activity.
const TOKEN_MAX: usize = 512;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// What a push is for, which says which of a device's tokens takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Alert,
    Voip,
    Liveactivity,
}

/// Which of Apple's two services a token is for: a build from Xcode gets sandbox tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Environment {
    Sandbox,
    Production,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Token {
    pub token: String,
    pub env: Environment,
}

impl Token {
    /// Whether `token` can be one: it goes into a URL as it is.
    pub fn shaped(token: &str) -> bool {
        (8..=TOKEN_MAX).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

/// Where the phone's owner is, which decides how loudly they are told.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Desk,
    #[default]
    Away,
    Drive,
    Sleep,
}

/// Quiet hours, from `start` up to `end` in minutes of the day, `offset` minutes east
/// of UTC. An `end` before `start` runs past midnight; equal, they cover nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Quiet {
    pub start: u16,
    pub end: u16,
    pub offset: i16,
}

impl Quiet {
    const DAY: i64 = 24 * 60;

    pub fn valid(&self) -> bool {
        i64::from(self.start) < Self::DAY
            && i64::from(self.end) < Self::DAY
            && (-12 * 60..=14 * 60).contains(&self.offset)
    }

    /// Whether `unix` seconds fall inside.
    // Called by nothing yet: escalation reads it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn covers(&self, unix: u64) -> bool {
        let minute = (i64::try_from(unix / 60).unwrap_or(i64::MAX - Self::DAY)
            + i64::from(self.offset))
        .rem_euclid(Self::DAY);
        let (start, end) = (i64::from(self.start), i64::from(self.end));
        match start <= end {
            true => (start..end).contains(&minute),
            false => minute >= start || minute < end,
        }
    }
}

/// What one paired device has told the relay, for one machine.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Device {
    #[serde(default)]
    pub tokens: BTreeMap<Kind, Token>,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub quiet: Option<Quiet>,
    /// When it last changed, in Unix seconds.
    #[serde(default)]
    pub updated: u64,
}

impl Device {
    /// Whether it says anything a fresh record would not.
    fn blank(&self) -> bool {
        self.tokens.is_empty() && self.mode == Mode::default() && self.quiet.is_none()
    }
}

/// Why a record was not changed.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// No room for another device.
    Full,
    Disk(anyhow::Error),
}

#[derive(Default)]
pub(crate) struct Store {
    /// `--data`, when records are kept on disk.
    dir: Option<PathBuf>,
    /// By machine id and device id.
    devices: Mutex<HashMap<(String, String), Device>>,
    /// Held across a change and its file, so files land in the order memory changed.
    writing: Mutex<()>,
}

fn named(id: &str, len: usize) -> bool {
    id.len() == len
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `dir`, made if missing, open to its owner only.
fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("cannot make {}", dir.display()))?;
    }
    let metadata = std::fs::metadata(dir)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
        bail!(
            "{} must be a directory only you can enter (chmod 700)",
            dir.display()
        );
    }
    Ok(())
}

/// Replace `path` with `bytes`, mode 600: readers see the whole old file or the whole new.
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let parent = path.parent().context("a record needs a directory")?;
    private_dir(parent)?;
    let temporary = parent.join(format!(".{}.tmp", crate::server::mint()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

impl Store {
    /// The records under `dir`, which is made if missing. A file that does not read as
    /// a record is said and left alone; a write that never finished is removed.
    pub fn open(dir: &Path) -> Result<Self> {
        private_dir(dir)?;
        let root = dir.join("devices");
        private_dir(&root)?;
        let mut devices = HashMap::new();
        for machine in std::fs::read_dir(&root)? {
            let machine = machine?;
            let Some(machine_id) = machine.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !named(&machine_id, MACHINE_LEN) || !machine.file_type()?.is_dir() {
                continue;
            }
            for file in std::fs::read_dir(machine.path())? {
                let path = file?.path();
                let name = path.file_name().and_then(|name| name.to_str());
                if name.is_some_and(|name| name.starts_with('.') && name.ends_with(".tmp")) {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                let Some(device_id) = name
                    .and_then(|name| name.strip_suffix(".json"))
                    .filter(|id| named(id, DEVICE_LEN))
                else {
                    continue;
                };
                let record = std::fs::read(&path)
                    .map_err(anyhow::Error::from)
                    .and_then(|bytes| Ok(serde_json::from_slice::<Device>(&bytes)?));
                match record {
                    Ok(record) => {
                        devices.insert((machine_id.clone(), device_id.to_string()), record);
                    }
                    Err(error) => {
                        eprintln!("bhai: relay skips {}: {error}", path.display());
                    }
                }
            }
        }
        Ok(Self {
            dir: Some(dir.to_path_buf()),
            devices: Mutex::new(devices),
            writing: Mutex::default(),
        })
    }

    pub fn len(&self) -> usize {
        lock(&self.devices).len()
    }

    pub fn device(&self, machine: &str, device: &str) -> Option<Device> {
        lock(&self.devices)
            .get(&(machine.to_string(), device.to_string()))
            .cloned()
    }

    fn path(&self, machine: &str, device: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        Some(
            dir.join("devices")
                .join(machine)
                .join(format!("{device}.json")),
        )
    }

    /// Apply `change` to a device's record, a fresh one if it has none, and answer what
    /// it is now. The file is written before memory changes, so a record the relay
    /// answers with is one it will still have after a restart; a record left blank is
    /// removed. This writes to disk: call it off the async threads.
    pub fn update(
        &self,
        machine: &str,
        device: &str,
        change: impl FnOnce(&mut Device),
    ) -> Result<Device, Refusal> {
        if !named(machine, MACHINE_LEN) || !named(device, DEVICE_LEN) {
            return Err(Refusal::Disk(anyhow::anyhow!(
                "not a machine and device id"
            )));
        }
        let _writing = lock(&self.writing);
        let key = (machine.to_string(), device.to_string());
        let old = {
            let devices = lock(&self.devices);
            let old = devices.get(&key).cloned();
            let theirs = devices.keys().filter(|(m, _)| m == machine).count();
            if old.is_none() && (devices.len() >= DEVICES || theirs >= DEVICES_PER_MACHINE) {
                return Err(Refusal::Full);
            }
            old
        };
        let mut new = old.clone().unwrap_or_default();
        change(&mut new);
        if old.as_ref().is_some_and(|old| *old == new) || (old.is_none() && new.blank()) {
            return Ok(new);
        }
        new.updated = crate::e2e::now();
        let path = self.path(machine, device);
        if new.blank() {
            if let Some(path) = &path {
                match std::fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(Refusal::Disk(error.into())),
                }
            }
            lock(&self.devices).remove(&key);
            return Ok(new);
        }
        if let Some(path) = &path {
            let bytes = serde_json::to_vec(&new).map_err(|error| Refusal::Disk(error.into()))?;
            write(path, &bytes).map_err(Refusal::Disk)?;
        }
        lock(&self.devices).insert(key, new.clone());
        Ok(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn machine(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    fn device(n: u8) -> String {
        format!("{n:02x}").repeat(16)
    }

    fn token(n: u8) -> Token {
        Token {
            token: format!("{n:02x}").repeat(32),
            env: Environment::Sandbox,
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn records_survive_a_restart_in_private_files() {
        let dir = crate::tools::temp_dir().join("data");
        let store = Store::open(&dir).unwrap();
        let (m, d) = (machine(1), device(2));
        let saved = store
            .update(&m, &d, |record| {
                record.tokens.insert(Kind::Alert, token(3));
                record.tokens.insert(Kind::Voip, token(4));
                record.mode = Mode::Drive;
                record.quiet = Some(Quiet {
                    start: 22 * 60,
                    end: 7 * 60,
                    offset: 330,
                });
            })
            .unwrap();
        assert!(saved.updated > 0);
        let file = dir.join("devices").join(&m).join(format!("{d}.json"));
        assert_eq!(mode(&file), 0o600);
        for dir in [&dir, &dir.join("devices"), &dir.join("devices").join(&m)] {
            assert_eq!(mode(dir), 0o700, "{}", dir.display());
        }
        // Nothing half-written is left beside it.
        let names: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(format!("{d}.json"))]);

        // A write that died, a file that is no record and a stray name are stepped over.
        let folder = file.parent().unwrap();
        std::fs::write(folder.join(".abc.tmp"), b"{").unwrap();
        std::fs::write(folder.join(format!("{}.json", device(9))), b"not json").unwrap();
        std::fs::write(folder.join("notes.txt"), b"hello").unwrap();
        let again = Store::open(&dir).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again.device(&m, &d), Some(saved));
        assert!(!folder.join(".abc.tmp").exists());
        assert_eq!(again.device(&m, &device(9)), None);

        // The same change again writes nothing; a record left blank goes.
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        again
            .update(&m, &d, |record| record.mode = Mode::Drive)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before
        );
        again
            .update(&m, &d, |record| *record = Device::default())
            .unwrap();
        assert!(!file.exists());
        assert_eq!(Store::open(&dir).unwrap().len(), 0);
    }

    #[test]
    fn a_data_directory_others_can_enter_is_refused() {
        let dir = crate::tools::temp_dir().join("data");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Store::open(&dir).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(Store::open(&dir).is_ok());
    }

    #[test]
    fn without_a_directory_records_live_in_memory_and_are_capped() {
        let store = Store::default();
        let m = machine(1);
        for n in 0..DEVICES_PER_MACHINE {
            store
                .update(&m, &device(n as u8), |record| record.mode = Mode::Desk)
                .unwrap();
        }
        let full = store.update(&m, &device(200), |record| record.mode = Mode::Desk);
        assert!(matches!(full, Err(Refusal::Full)));
        // One already there still changes, and another machine has its own room.
        assert_eq!(
            store
                .update(&m, &device(0), |record| record.mode = Mode::Sleep)
                .unwrap()
                .mode,
            Mode::Sleep
        );
        assert!(
            store
                .update(&machine(2), &device(200), |record| record.mode = Mode::Desk)
                .is_ok()
        );
        // An id that is not one never becomes a path.
        for (m, d) in [
            ("../x", device(1)),
            (machine(0xab).to_uppercase().as_str(), device(1)),
        ] {
            assert!(matches!(
                store.update(m, &d, |record| record.mode = Mode::Desk),
                Err(Refusal::Disk(_))
            ));
        }
    }

    #[test]
    fn quiet_hours_follow_the_devices_clock_and_wrap_midnight() {
        let night = Quiet {
            start: 22 * 60,
            end: 7 * 60,
            offset: 330,
        };
        assert!(night.valid());
        // 2026-12-18 00:00 UTC is 05:30 at +05:30.
        let midnight = 1_797_552_000;
        assert_eq!(midnight % 86_400, 0);
        assert!(night.covers(midnight));
        assert!(night.covers(midnight + 89 * 60));
        assert!(!night.covers(midnight + 90 * 60));
        assert!(!night.covers(midnight + 16 * 3600 + 29 * 60));
        assert!(night.covers(midnight + 16 * 3600 + 30 * 60));
        let lunch = Quiet {
            start: 12 * 60,
            end: 13 * 60,
            offset: -480,
        };
        assert!(!lunch.covers(midnight + 20 * 3600 - 60));
        assert!(lunch.covers(midnight + 20 * 3600));
        assert!(!lunch.covers(midnight + 21 * 3600));
        let never = Quiet {
            start: 60,
            end: 60,
            offset: 0,
        };
        assert!(!never.covers(midnight + 3600));
        for bad in [
            Quiet {
                start: 1440,
                end: 0,
                offset: 0,
            },
            Quiet {
                start: 0,
                end: 1440,
                offset: 0,
            },
            Quiet {
                start: 0,
                end: 1,
                offset: 900,
            },
        ] {
            assert!(!bad.valid());
        }
    }

    #[test]
    fn a_token_is_hex_of_a_sane_length() {
        assert!(Token::shaped(&"ab".repeat(32)));
        assert!(Token::shaped(&"AB12".repeat(40)));
        for bad in ["", "abc", &"g".repeat(64), &"a".repeat(513), "ab/../cd"] {
            assert!(!Token::shaped(bad), "{bad}");
        }
    }
}
