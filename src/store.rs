//! What the relay keeps across restarts: one JSON file per record under `--data`, and
//! memory only without it. Nothing here is session content: a device's push tokens, its
//! mode and its quiet hours, and the notes it sealed before sending them.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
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
/// The sealed bytes of one note, the notes one device keeps and their sealed bytes in
/// all, and the devices that keep any. Past the last a device with none is refused
/// rather than another's dropped.
pub(crate) const NOTE_BYTES: usize = 4096;
const NOTES_PER_DEVICE: usize = 200;
const NOTE_BYTES_PER_DEVICE: usize = 128 * 1024;
const NOTE_OWNERS: usize = 1024;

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

/// One note as its device sealed it. The relay has no key that opens it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Note {
    /// The sealed bytes, base64url without padding.
    pub ciphertext: String,
    /// When the relay took it, in Unix seconds.
    pub updated: u64,
}

impl Note {
    /// How many sealed bytes `ciphertext` is, if it is base64url of at least one.
    pub fn sealed(ciphertext: &str) -> Option<usize> {
        let bytes = B64.decode(ciphertext).ok()?;
        (!bytes.is_empty()).then_some(bytes.len())
    }

    pub fn size(&self) -> usize {
        self.ciphertext.len() * 3 / 4
    }

    /// `id` as notes are named, if it is a UUID: lowercase, with hyphens.
    pub fn id(id: &str) -> Option<String> {
        let id = uuid::Uuid::parse_str(id).ok()?;
        Some(id.hyphenated().to_string())
    }
}

/// Why a record was not changed.
#[derive(Debug)]
pub(crate) enum Refusal {
    /// No room for another device.
    Full,
    /// The device's own notes are at their cap.
    Crowded,
    Disk(anyhow::Error),
}

#[derive(Default)]
pub(crate) struct Store {
    /// `--data`, when records are kept on disk.
    dir: Option<PathBuf>,
    /// By machine id and device id.
    devices: Mutex<HashMap<(String, String), Device>>,
    /// By device id, then note id. A device is its key, whichever machine it logged in
    /// for, so its notes are not one machine's.
    notes: Mutex<HashMap<String, BTreeMap<String, Note>>>,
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

/// The folders of `root` whose names `named` takes.
fn folders(root: &Path, named: impl Fn(&str) -> bool) -> Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    for folder in std::fs::read_dir(root)? {
        let folder = folder?;
        let Some(name) = folder.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if named(&name) && folder.file_type()?.is_dir() {
            found.push((name, folder.path()));
        }
    }
    Ok(found)
}

/// The records in `dir`, each a file `<id>.json` whose id `named` takes. A file that
/// does not read as a record is said and left alone; a write that never finished is
/// removed.
fn records<T: serde::de::DeserializeOwned>(
    dir: &Path,
    named: impl Fn(&str) -> bool,
) -> Result<Vec<(String, T)>> {
    let mut found = Vec::new();
    for file in std::fs::read_dir(dir)? {
        let path = file?.path();
        let name = path.file_name().and_then(|name| name.to_str());
        if name.is_some_and(|name| name.starts_with('.') && name.ends_with(".tmp")) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let Some(id) = name
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| named(id))
        else {
            continue;
        };
        let record = std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(serde_json::from_slice::<T>(&bytes)?));
        match record {
            Ok(record) => found.push((id.to_string(), record)),
            Err(error) => eprintln!("bhai: relay skips {}: {error}", path.display()),
        }
    }
    Ok(found)
}

impl Store {
    /// The records under `dir`, which is made if missing. A file that does not read as
    /// a record is said and left alone; a write that never finished is removed.
    pub fn open(dir: &Path) -> Result<Self> {
        private_dir(dir)?;
        let root = dir.join("devices");
        private_dir(&root)?;
        let mut devices = HashMap::new();
        for (machine, folder) in folders(&root, |name| named(name, MACHINE_LEN))? {
            for (device, record) in records::<Device>(&folder, |id| named(id, DEVICE_LEN))? {
                devices.insert((machine.clone(), device), record);
            }
        }
        let root = dir.join("notes");
        private_dir(&root)?;
        let mut notes = HashMap::new();
        for (device, folder) in folders(&root, |name| named(name, DEVICE_LEN))? {
            let kept: BTreeMap<String, Note> =
                records::<Note>(&folder, |id| Note::id(id).as_deref() == Some(id))?
                    .into_iter()
                    .filter(|(_, note)| Note::sealed(&note.ciphertext).is_some())
                    .collect();
            if !kept.is_empty() {
                notes.insert(device, kept);
            }
        }
        Ok(Self {
            dir: Some(dir.to_path_buf()),
            devices: Mutex::new(devices),
            notes: Mutex::new(notes),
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

    /// How many devices keep notes.
    pub fn noted(&self) -> usize {
        lock(&self.notes).len()
    }

    /// A device's notes, by id.
    pub fn notes(&self, device: &str) -> Vec<(String, Note)> {
        lock(&self.notes)
            .get(device)
            .map(|notes| {
                notes
                    .iter()
                    .map(|(id, note)| (id.clone(), note.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn note_path(&self, device: &str, id: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        Some(dir.join("notes").join(device).join(format!("{id}.json")))
    }

    /// Keep `ciphertext` as a device's note `id`, in place of the one it had under that
    /// id, and answer the note. The same bytes again change nothing. The file is
    /// written before memory changes. This writes to disk: call it off the async
    /// threads.
    pub fn keep_note(&self, device: &str, id: &str, ciphertext: String) -> Result<Note, Refusal> {
        let size = Note::sealed(&ciphertext).filter(|size| *size <= NOTE_BYTES);
        let (true, true, Some(size)) = (
            named(device, DEVICE_LEN),
            Note::id(id).as_deref() == Some(id),
            size,
        ) else {
            return Err(Refusal::Disk(anyhow::anyhow!("not a device's note")));
        };
        let _writing = lock(&self.writing);
        {
            let notes = lock(&self.notes);
            let mine = notes.get(device);
            let old = mine.and_then(|mine| mine.get(id));
            if let Some(old) = old.filter(|old| old.ciphertext == ciphertext) {
                return Ok(old.clone());
            }
            if mine.is_none() && notes.len() >= NOTE_OWNERS {
                return Err(Refusal::Full);
            }
            let count = mine.map_or(0, BTreeMap::len);
            let bytes: usize = mine.map_or(0, |mine| mine.values().map(Note::size).sum());
            if (old.is_none() && count >= NOTES_PER_DEVICE)
                || bytes - old.map_or(0, Note::size) + size > NOTE_BYTES_PER_DEVICE
            {
                return Err(Refusal::Crowded);
            }
        }
        let note = Note {
            ciphertext,
            updated: crate::e2e::now(),
        };
        if let Some(path) = self.note_path(device, id) {
            let bytes = serde_json::to_vec(&note).map_err(|error| Refusal::Disk(error.into()))?;
            write(&path, &bytes).map_err(Refusal::Disk)?;
        }
        lock(&self.notes)
            .entry(device.to_string())
            .or_default()
            .insert(id.to_string(), note.clone());
        Ok(note)
    }

    /// Forget a device's note `id`, and answer whether it had one. This writes to
    /// disk: call it off the async threads.
    pub fn drop_note(&self, device: &str, id: &str) -> Result<bool, Refusal> {
        let _writing = lock(&self.writing);
        let has = |notes: &HashMap<String, BTreeMap<String, Note>>| {
            notes.get(device).is_some_and(|mine| mine.contains_key(id))
        };
        if !has(&lock(&self.notes)) {
            return Ok(false);
        }
        if let Some(path) = self.note_path(device, id) {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(Refusal::Disk(error.into())),
            }
        }
        let mut notes = lock(&self.notes);
        if let Some(mine) = notes.get_mut(device) {
            mine.remove(id);
            if mine.is_empty() {
                notes.remove(device);
                // The folder goes with its last note; one that will not go is harmless.
                if let Some(folder) = self.note_path(device, id).as_deref().and_then(Path::parent) {
                    let _ = std::fs::remove_dir(folder);
                }
            }
        }
        Ok(true)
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

    #[test]
    fn notes_are_kept_by_device_capped_and_gone_when_dropped() {
        let dir = crate::tools::temp_dir().join("data");
        let store = Store::open(&dir).unwrap();
        let d = device(2);
        let id = |n: usize| format!("00000000-0000-4000-8000-{n:012x}");
        let sealed = |byte: u8, len: usize| B64.encode(vec![byte; len]);
        let first = store.keep_note(&d, &id(1), sealed(1, 30)).unwrap();
        assert_eq!(first.size(), 30);
        let file = dir.join("notes").join(&d).join(format!("{}.json", id(1)));
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        // The same bytes again write nothing; other bytes take the note's place.
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(store.keep_note(&d, &id(1), sealed(1, 30)).unwrap(), first);
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before
        );
        assert_eq!(
            store.keep_note(&d, &id(1), sealed(2, 31)).unwrap().size(),
            31
        );
        assert_eq!(store.notes(&d).len(), 1);

        // A device keeps so many, whatever their size, and another has its own room.
        for n in 2..=NOTES_PER_DEVICE {
            store.keep_note(&d, &id(n), sealed(3, 1)).unwrap();
        }
        let one_more = store.keep_note(&d, &id(NOTES_PER_DEVICE + 1), sealed(3, 1));
        assert!(matches!(one_more, Err(Refusal::Crowded)));
        assert!(store.keep_note(&d, &id(2), sealed(4, 2)).is_ok());
        assert!(store.keep_note(&device(3), &id(1), sealed(5, 5)).is_ok());
        assert_eq!(store.noted(), 2);

        // What is no note never becomes a path.
        for (device, id, ciphertext) in [
            ("../x".to_string(), id(1), sealed(1, 1)),
            (d.clone(), "../x".to_string(), sealed(1, 1)),
            (d.clone(), id(0xab).to_uppercase(), sealed(1, 1)),
            (d.clone(), id(1), String::new()),
            (d.clone(), id(1), "a/b+".to_string()),
            (d.clone(), id(1), sealed(1, NOTE_BYTES + 1)),
        ] {
            assert!(matches!(
                store.keep_note(&device, &id, ciphertext),
                Err(Refusal::Disk(_))
            ));
        }

        // A restart reads them, stepping over what is no note; dropped ones are gone,
        // and the folder with the last.
        let folder = file.parent().unwrap();
        std::fs::write(folder.join(".abc.tmp"), b"{").unwrap();
        std::fs::write(folder.join(format!("{}.json", id(999))), b"not json").unwrap();
        std::fs::write(folder.join("note.json"), b"{}").unwrap();
        let again = Store::open(&dir).unwrap();
        assert_eq!(again.notes(&d), store.notes(&d));
        assert_eq!(again.notes(&d).len(), NOTES_PER_DEVICE);
        assert!(!folder.join(".abc.tmp").exists());
        assert!(again.drop_note(&device(3), &id(1)).unwrap());
        assert!(!again.drop_note(&device(3), &id(1)).unwrap());
        assert!(!dir.join("notes").join(device(3)).exists());
        assert_eq!(Store::open(&dir).unwrap().noted(), 1);
    }

    #[test]
    fn only_so_many_devices_keep_notes() {
        let store = Store::default();
        let id = "00000000-0000-4000-8000-000000000001";
        let device = |n: usize| format!("{n:032x}");
        for n in 0..NOTE_OWNERS {
            store.keep_note(&device(n), id, "AA".to_string()).unwrap();
        }
        let full = store.keep_note(&device(NOTE_OWNERS), id, "AA".to_string());
        assert!(matches!(full, Err(Refusal::Full)));
        // One that keeps notes already still does, and one that drops its last makes room.
        assert!(store.keep_note(&device(0), id, "AQ".to_string()).is_ok());
        assert!(store.drop_note(&device(1), id).unwrap());
        assert!(
            store
                .keep_note(&device(NOTE_OWNERS), id, "AA".to_string())
                .is_ok()
        );
    }
}
