//! The daemon's record of what remote requests asked of the machine: one JSON line per
//! remote POST in `~/.bhai/audit.jsonl`, readable only by the user, rotated to
//! `audit.jsonl.1` once it passes `ROTATE`. Bodies are not kept, only who asked for which
//! route and how it was answered.

use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde_json::{Value, json};

/// The size the live file is rotated at; with the one rotated file, about twice this
/// is kept.
const ROTATE: u64 = 1024 * 1024;
/// Entries one `GET /audit` answers when not told, and at most.
pub const PAGE: usize = 50;
pub const PAGE_MAX: usize = 500;

/// One remote request, as the daemon answered it.
pub struct Entry {
    /// The paired device's id; none on the legacy path.
    pub device: Option<String>,
    pub path: String,
    pub request: Option<String>,
    pub status: u16,
}

pub struct Audit {
    home: PathBuf,
    path: PathBuf,
    /// The next entry's number, read from the files on the first write.
    next: Mutex<Option<u64>>,
}

fn rotated(path: &Path) -> PathBuf {
    path.with_extension("jsonl.1")
}

impl Audit {
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            path: home.join(".bhai/audit.jsonl"),
            next: Mutex::new(None),
        }
    }

    /// Every entry kept, oldest first.
    fn entries(&self) -> Vec<Value> {
        let mut entries = Vec::new();
        for path in [rotated(&self.path), self.path.clone()] {
            let Ok(file) = std::fs::File::open(&path) else {
                continue;
            };
            entries.extend(
                std::io::BufReader::new(file)
                    .lines()
                    .map_while(Result::ok)
                    .filter_map(|line| serde_json::from_str::<Value>(&line).ok()),
            );
        }
        entries
    }

    /// Append `entry`, numbered after the last one kept.
    pub fn record(&self, entry: Entry) -> Result<()> {
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let n = match *next {
            Some(n) => n,
            None => self
                .entries()
                .last()
                .and_then(|last| last["n"].as_u64())
                .map_or(1, |n| n + 1),
        };
        let name = entry.device.as_ref().and_then(|id| {
            crate::e2e::devices(&self.home)
                .ok()?
                .into_iter()
                .find(|device| device.id == *id)
                .map(|device| device.name)
        });
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let line = json!({
            "n": n,
            "at": at,
            "device": entry.device,
            "name": name,
            "method": "POST",
            "path": entry.path,
            "request": entry.request,
            "status": entry.status,
        });
        if let Some(dir) = self.path.parent() {
            crate::sessions::private_dir(dir)?;
        }
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() >= ROTATE) {
            std::fs::rename(&self.path, rotated(&self.path))?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path)?;
        writeln!(file, "{line}")?;
        *next = Some(n + 1);
        Ok(())
    }

    /// Up to `limit` entries numbered below `before`, newest first. `next` is the
    /// `before` for the page after, none at the oldest kept.
    pub fn read(&self, before: Option<u64>, limit: usize) -> Value {
        let mut entries: Vec<Value> = self
            .entries()
            .into_iter()
            .rev()
            .filter(|entry| before.is_none_or(|before| entry["n"].as_u64() < Some(before)))
            .take(limit + 1)
            .collect();
        let more = entries.len() > limit;
        entries.truncate(limit);
        let next = match more {
            true => entries.last().map(|entry| entry["n"].clone()),
            false => None,
        };
        json!({ "entries": entries, "next": next })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> Entry {
        Entry {
            device: Some("dev-1".into()),
            path: path.into(),
            request: None,
            status: 200,
        }
    }

    #[test]
    fn entries_are_numbered_paged_newest_first_and_kept_private() {
        let home = crate::tools::temp_dir();
        let audit = Audit::new(&home);
        for n in 0..5 {
            audit
                .record(entry(&format!("/sessions/s/prompt{n}")))
                .unwrap();
        }
        let page = audit.read(None, 2);
        let paths: Vec<&str> = page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["/sessions/s/prompt4", "/sessions/s/prompt3"]);
        assert_eq!(page["next"], 4);
        assert_eq!(page["entries"][0]["device"], "dev-1");
        let last = audit.read(Some(2), 10);
        assert_eq!(last["entries"].as_array().unwrap().len(), 1);
        assert!(last["next"].is_null());
        // A new run numbers on from what the file holds.
        Audit::new(&home).record(entry("/freeze")).unwrap();
        assert_eq!(audit.read(None, 1)["entries"][0]["n"], 6);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(home.join(".bhai/audit.jsonl"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_full_file_is_rotated_and_still_read() {
        let home = crate::tools::temp_dir();
        let audit = Audit::new(&home);
        audit.record(entry("/first")).unwrap();
        let live = home.join(".bhai/audit.jsonl");
        let padding = format!("{}\n", "x".repeat(ROTATE as usize));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .unwrap()
            .write_all(padding.as_bytes())
            .unwrap();
        audit.record(entry("/second")).unwrap();
        assert!(home.join(".bhai/audit.jsonl.1").exists());
        assert!(std::fs::metadata(&live).unwrap().len() < 1000);
        let all = audit.read(None, 10);
        let paths: Vec<&str> = all["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["/second", "/first"]);
    }
}
