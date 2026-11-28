//! Read a file as numbered lines. Needs no approval.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::{Value, json};

use super::{BoxFuture, MAX_OUTPUT, Tool, path_arg, truncate};

pub const NAME: &str = "read";

/// Lines returned when the call gives no limit.
const DEFAULT_LIMIT: usize = 2000;
/// Stop emitting lines with this much of the output cap left. Without it the generic
/// truncate cuts the middle out of the window and the footer names a line that is not
/// there, which on a file of a few hundred lines is a hole in an ordinary read.
const BUDGET: usize = MAX_OUTPUT - 1024;

#[derive(Default)]
pub struct Read {
    pub seen: Seen,
}

/// Each file's modification time and length as the model last saw it, through `read` or
/// its own `write`, `edit` and `apply_patch`. Shared by one registry's file tools, and keyed
/// by the file a path names once its links are followed.
#[derive(Clone, Default)]
pub struct Seen(Arc<Mutex<HashMap<PathBuf, Stamp>>>);

type Stamp = (Option<SystemTime>, u64);

fn stamp(meta: &std::fs::Metadata) -> Stamp {
    (meta.modified().ok(), meta.len())
}

fn key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

impl Seen {
    /// Remembers `path` as it is on disk now.
    pub fn record(&self, path: &Path) {
        if let Ok(meta) = std::fs::metadata(path) {
            self.record_meta(path, &meta);
        }
    }

    fn record_meta(&self, path: &Path, meta: &std::fs::Metadata) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(key(path), stamp(meta));
    }

    /// An error when `path` changed on disk since it was last seen. A file never seen
    /// passes, and so does one that is gone, which the edit itself reports.
    pub fn check(&self, path: &Path) -> Result<(), String> {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(seen) = map.get(&key(path)) else {
            return Ok(());
        };
        match std::fs::metadata(path) {
            Ok(meta) if stamp(&meta) != *seen => Err(format!(
                "{} changed on disk since it was last read. Read it again before editing.",
                path.display()
            )),
            _ => Ok(()),
        }
    }
}

impl Tool for Read {
    fn name(&self) -> &str {
        NAME
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "name": NAME,
            "description": "Read a text file and return its lines numbered from 1. Use \
        `offset` and `limit` to page through large files. Runs without approval.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path of the file."
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Line number to start from, 1-based. Defaults to 1."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum lines to return. Defaults to 2000."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        })
    }

    fn needs_approval(&self) -> bool {
        false
    }

    fn parallel(&self) -> bool {
        true
    }

    fn describe(&self, args: &Value) -> Result<String, String> {
        let path = path_arg(args)?;
        let (offset, limit) = range(args)?;
        Ok(match limit {
            Some(limit) => format!("read {} (lines {offset}+{limit})", path.display()),
            None if offset > 1 => format!("read {} (from line {offset})", path.display()),
            None => format!("read {}", path.display()),
        })
    }

    fn execute<'a>(&'a self, args: &'a Value) -> BoxFuture<'a, (String, bool)> {
        Box::pin(async move {
            let result = path_arg(args).and_then(|path| {
                let (offset, limit) = range(args)?;
                read(path, offset, limit.unwrap_or(DEFAULT_LIMIT), &self.seen)
            });
            match result {
                Ok(output) => (truncate(&crate::redact::apply(&output)), true),
                Err(e) => (e, false),
            }
        })
    }
}

/// The 1-based offset and the optional limit.
fn range(args: &Value) -> Result<(usize, Option<usize>), String> {
    let number = |key: &str| match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| *n > 0)
            .map(|n| Some(n as usize))
            .ok_or_else(|| format!("`{key}` must be a positive integer.")),
    };
    Ok((number("offset")?.unwrap_or(1), number("limit")?))
}

fn read(path: &Path, offset: usize, limit: usize, seen: &Seen) -> Result<String, String> {
    let fail = |e: &dyn std::fmt::Display| format!("Could not read {}: {e}", path.display());
    let meta = std::fs::metadata(path).map_err(|e| fail(&e))?;
    // A directory is not a file to read, and a fifo or `/dev/zero` never ends.
    if !meta.is_file() {
        return Err(format!("{} is not a regular file.", path.display()));
    }
    let mut file = BufReader::new(std::fs::File::open(path).map_err(|e| fail(&e))?);
    // Stamped before the read, so a write racing it leaves a stale stamp, never a fresh one.
    seen.record_meta(path, &meta);

    // The last line of the window. Saturating: the model may send any positive u64, and
    // `offset - 1 + limit` overflows on one large enough.
    let end = offset.saturating_add(limit).saturating_sub(1);
    let mut out = String::new();
    let mut raw = Vec::new();
    let mut total = 0;
    // The last line actually emitted, which is what the footer resumes from.
    let mut last = 0;
    loop {
        raw.clear();
        if file.read_until(b'\n', &mut raw).map_err(|e| fail(&e))? == 0 {
            break;
        }
        total += 1;
        // Past the window or past the budget, the rest is read only to be counted, so a
        // window into a large file never holds more than its own lines.
        if total < offset || total > end || out.len() >= BUDGET {
            continue;
        }
        let text = String::from_utf8_lossy(&raw);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let text = text.strip_suffix('\r').unwrap_or(text);
        out.push_str(&format!("{total:>6}\t{text}\n"));
        last = total;
    }

    if total == 0 {
        return Ok("(empty file)".to_string());
    }
    if offset > total {
        return Err(format!(
            "offset {offset} is past the end; the file has {total} lines."
        ));
    }
    if last < total {
        out.push_str(&format!(
            "[showing lines {offset}-{last} of {total}; continue with offset {}]\n",
            last + 1
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(lines: usize) -> std::path::PathBuf {
        let path = super::super::temp_dir().join("f.txt");
        let body: String = (1..=lines).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn returns_numbered_lines() {
        let out = read(&file(3), 1, DEFAULT_LIMIT, &Seen::default()).unwrap();
        assert_eq!(out, "     1\tline 1\n     2\tline 2\n     3\tline 3\n");
    }

    #[test]
    fn offset_and_limit_select_a_window() {
        let out = read(&file(10), 4, 2, &Seen::default()).unwrap();
        assert!(out.starts_with("     4\tline 4\n     5\tline 5\n"), "{out}");
        assert!(!out.contains("line 6"), "{out}");
        assert!(
            out.contains("lines 4-5 of 10; continue with offset 6"),
            "{out}"
        );
    }

    #[test]
    fn offset_past_the_end_is_an_error() {
        let err = read(&file(2), 5, 1, &Seen::default()).unwrap_err();
        assert!(err.contains("has 2 lines"), "{err}");
    }

    /// The generic truncate would cut the middle out of the window and leave a footer
    /// naming a line that is not in it, so the budget stops at a real last line.
    #[test]
    fn a_window_too_big_to_return_stops_at_a_line_the_footer_names() {
        let out = read(&file(2000), 1, DEFAULT_LIMIT, &Seen::default()).unwrap();
        assert!(out.len() <= MAX_OUTPUT, "{}", out.len());
        let footer = out.lines().last().unwrap();
        let last = out
            .lines()
            .rev()
            .nth(1)
            .and_then(|l| l.split_whitespace().next())
            .unwrap();
        assert!(
            footer.contains(&format!("lines 1-{last} of 2000")),
            "{footer}"
        );
        assert!(
            footer.contains(&format!(
                "continue with offset {}",
                last.parse::<u32>().unwrap() + 1
            )),
            "{footer}"
        );
        assert!(!out.contains("bytes trimmed"), "no hole in the middle");
    }

    #[test]
    fn a_limit_that_would_overflow_the_last_line_is_still_a_window() {
        let out = read(&file(3), 2, usize::MAX, &Seen::default()).unwrap();
        assert_eq!(out, "     2\tline 2\n     3\tline 3\n");
    }

    #[test]
    fn what_is_not_a_regular_file_is_refused() {
        let dir = super::super::temp_dir();
        let err = read(&dir, 1, DEFAULT_LIMIT, &Seen::default()).unwrap_err();
        assert!(err.ends_with("is not a regular file."), "{err}");
    }

    #[test]
    fn rejects_bad_ranges() {
        assert!(range(&json!({"offset": 0})).is_err());
        assert!(range(&json!({"limit": "5"})).is_err());
        assert_eq!(range(&json!({"limit": 5})).unwrap(), (1, Some(5)));
    }

    #[tokio::test]
    async fn registered_secrets_are_redacted_from_a_read() {
        crate::redact::register("read-test-secret-value");
        let path = super::super::temp_dir().join("secret.txt");
        std::fs::write(&path, "key=read-test-secret-value\n").unwrap();
        let (out, ok) = Read::default()
            .execute(&json!({"path": path.to_str().unwrap()}))
            .await;
        assert!(ok, "{out}");
        assert!(out.contains("key=[REDACTED]"), "{out}");
        assert!(!out.contains("read-test-secret-value"), "{out}");
    }

    #[tokio::test]
    async fn a_missing_file_fails() {
        let path = super::super::temp_dir().join("missing");
        let args = json!({"path": path.to_str().unwrap()});
        let (out, ok) = Read::default().execute(&args).await;
        assert!(!ok);
        assert!(out.contains("Could not read"), "{out}");
    }
}
