//! Write a whole file, creating parent directories, after permission-policy approval.

use std::path::Path;

use serde_json::{Value, json};

use super::read::Seen;
use super::{BoxFuture, Tool, path_arg, string_arg};

pub const NAME: &str = "write";

#[derive(Default)]
pub struct Write {
    /// Stamped after a write, so an `edit` that follows needs no `read` between.
    pub seen: Seen,
}

impl Tool for Write {
    fn name(&self) -> &str {
        NAME
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "name": NAME,
            "description": "Create or overwrite a file with the given content, creating \
        missing parent directories. Writes go through the permission policy. Prefer `edit` for changes to an \
        existing file.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path of the file."
                    },
                    "content": {
                        "type": "string",
                        "description": "The full new content of the file."
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }
        })
    }

    fn needs_approval(&self) -> bool {
        true
    }

    fn describe(&self, args: &Value) -> Result<String, String> {
        let (path, content) = parse(args)?;
        // Creating a file and replacing one are the same call, and the approval line is
        // where that difference has to be visible.
        let over = match std::fs::metadata(path) {
            Ok(meta) => format!("over {} bytes", meta.len()),
            Err(_) => "new file".to_string(),
        };
        Ok(format!(
            "write {} ({} bytes, {over})",
            path.display(),
            content.len()
        ))
    }

    fn preview(&self, args: &Value) -> Option<String> {
        let (path, content) = parse(args).ok()?;
        // A file that is there but not text has nothing to diff against.
        let old = match super::preview_text(path) {
            Ok(old) => old,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(_) => return None,
        };
        crate::diff::unified(&old, content)
    }

    fn execute<'a>(&'a self, args: &'a Value) -> BoxFuture<'a, (String, bool)> {
        Box::pin(async move {
            match parse(args).and_then(|(path, content)| {
                let output = write(path, content)?;
                self.seen.record(path);
                Ok(output)
            }) {
                Ok(output) => (output, true),
                Err(e) => (e, false),
            }
        })
    }
}

fn parse(args: &Value) -> Result<(&Path, &str), String> {
    let path = path_arg(args)?;
    let content = string_arg(args, "content")
        .ok_or_else(|| "missing required string field `content`.".to_string())?;
    Ok((path, content))
}

fn write(path: &Path, content: &str) -> Result<String, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    super::patch::replace(path, content)
        .map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    Ok(format!(
        "Wrote {} bytes to {}.",
        content.len(),
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_missing_parent_directories() {
        let path = super::super::temp_dir().join("a/b/c.txt");
        let out = write(&path, "hello").unwrap();
        assert!(out.contains("5 bytes"), "{out}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
    }

    #[cfg(unix)]
    #[test]
    fn replaces_the_file_rather_than_truncating_it() {
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt;
        let dir = super::super::temp_dir();
        let path = dir.join("run.sh");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o750)).unwrap();
        let mut held = std::fs::File::open(&path).unwrap();
        write(&path, "new").unwrap();
        // A reader that opened it before still sees the whole old file.
        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "old");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(names.len(), 1, "no temp file left behind");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_file_stays_unwritten() {
        use std::os::unix::fs::PermissionsExt;
        let dir = super::super::temp_dir();
        let path = dir.join("locked.txt");
        std::fs::write(&path, "kept").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(write(&path, "lost").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn writes_through_a_link_even_a_dangling_one() {
        let dir = super::super::temp_dir();
        let (file, link) = (dir.join("file.txt"), dir.join("link.txt"));
        std::os::unix::fs::symlink("file.txt", &link).unwrap();
        write(&link, "made").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "made");
        write(&link, "again").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "again");
        assert!(link.symlink_metadata().unwrap().is_symlink());
        // Not a regular file, so written in place rather than renamed over.
        write(Path::new("/dev/null"), "x").unwrap();
        assert!(!std::fs::metadata("/dev/null").unwrap().is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn previews_a_new_file_and_an_overwrite() {
        let path = super::super::temp_dir().join("p.txt");
        let args = json!({"path": path, "content": "a\nb\n"});
        assert_eq!(
            Write::default().preview(&args).unwrap(),
            "@@ -0,0 +1,2 @@\n+a\n+b"
        );
        std::fs::write(&path, "a\nc\n").unwrap();
        assert_eq!(
            Write::default().preview(&args).unwrap(),
            "@@ -1,2 +1,2 @@\n a\n-c\n+b"
        );
        std::fs::write(&path, b"\xff\xfe").unwrap();
        assert_eq!(
            Write::default().preview(&args),
            None,
            "not text, so nothing to diff"
        );
        std::fs::write(&path, vec![b'a'; (1 << 20) + 1]).unwrap();
        assert_eq!(
            Write::default().preview(&args),
            None,
            "too large to read before asking"
        );
    }

    #[test]
    fn previews_nothing_for_a_path_that_is_not_a_regular_file() {
        let dir = super::super::temp_dir();
        assert_eq!(
            Write::default().preview(&json!({"path": dir, "content": "a"})),
            None
        );
        // Read to the end, this would never return.
        #[cfg(unix)]
        assert_eq!(
            Write::default().preview(&json!({"path": "/dev/zero", "content": "a"})),
            None
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn describes_the_path_and_size() {
        let dir = super::super::temp_dir();
        let fresh = dir.join("x.txt");
        let args = json!({"path": fresh, "content": "abc"});
        assert_eq!(
            Write::default().describe(&args).unwrap(),
            format!("write {} (3 bytes, new file)", fresh.display())
        );
        // The one gate that matters has to say a create from an overwrite.
        std::fs::write(&fresh, "0123456789").unwrap();
        assert_eq!(
            Write::default().describe(&args).unwrap(),
            format!("write {} (3 bytes, over 10 bytes)", fresh.display())
        );
        let _ = std::fs::remove_dir_all(dir);
        assert!(
            Write::default()
                .describe(&json!({"path": "x.txt", "content": ""}))
                .is_err()
        );
        assert!(
            Write::default()
                .describe(&json!({"path": "/tmp/x.txt"}))
                .is_err()
        );
    }
}
