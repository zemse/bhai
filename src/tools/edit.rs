//! Replace text in a file, after permission-policy approval. Tries an exact match first, then a
//! unique match that ignores indentation and trailing whitespace on each line. A file
//! changed on disk since the model last read it is refused.

use std::path::Path;

use serde_json::{Value, json};

use super::read::Seen;
use super::{BoxFuture, Tool, path_arg, string_arg};

pub const NAME: &str = "edit";

#[derive(Default)]
pub struct Edit {
    pub seen: Seen,
}

struct Args<'a> {
    path: &'a Path,
    old: &'a str,
    new: &'a str,
    replace_all: bool,
}

impl Tool for Edit {
    fn name(&self) -> &str {
        NAME
    }

    fn schema(&self) -> Value {
        json!({
            "type": "function",
            "name": NAME,
            "description": "Replace `old_string` with `new_string` in a file. `old_string` \
        must match exactly one place unless `replace_all` is set; include enough surrounding lines \
        to make it unique. Edits go through the permission policy. Read the file first.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path of the file."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "The text to replace."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "The replacement text."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace every exact occurrence. Defaults to false."
                    }
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }
        })
    }

    fn needs_approval(&self) -> bool {
        true
    }

    fn describe(&self, args: &Value) -> Result<String, String> {
        let args = parse(args)?;
        let lines = |s: &str| s.lines().count().max(1);
        Ok(format!(
            "edit {} ({} lines -> {} lines{})",
            args.path.display(),
            lines(args.old),
            lines(args.new),
            if args.replace_all {
                ", all matches"
            } else {
                ""
            }
        ))
    }

    fn preview(&self, args: &Value) -> Option<String> {
        let args = parse(args).ok()?;
        let content = super::preview_text(args.path).ok()?;
        let (updated, _) = apply(&content, args.old, args.new, args.replace_all).ok()?;
        crate::diff::unified(&content, &updated)
    }

    fn execute<'a>(&'a self, args: &'a Value) -> BoxFuture<'a, (String, bool)> {
        Box::pin(async move {
            match parse(args).and_then(|args| edit_file(&args, &self.seen)) {
                Ok(output) => (output, true),
                Err(e) => (e, false),
            }
        })
    }
}

fn parse(args: &Value) -> Result<Args<'_>, String> {
    let path = path_arg(args)?;
    let field = |key: &str| {
        string_arg(args, key).ok_or_else(|| format!("missing required string field `{key}`."))
    };
    let (old, new) = (field("old_string")?, field("new_string")?);
    if old.is_empty() {
        return Err("`old_string` is empty; use `write` to create a file.".to_string());
    }
    if old == new {
        return Err("`old_string` and `new_string` are identical.".to_string());
    }
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Args {
        path,
        old,
        new,
        replace_all,
    })
}

fn edit_file(args: &Args, seen: &Seen) -> Result<String, String> {
    let path = args.path;
    seen.check(path)?;
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    let (updated, note) = apply(&content, args.old, args.new, args.replace_all)?;
    super::patch::replace(path, &updated)
        .map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    seen.record(path);
    Ok(format!("Edited {}: {note}.", path.display()))
}

/// The edited content and a note on how it matched.
fn apply(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, String), String> {
    match content.matches(old).count() {
        0 => {}
        1 => return Ok((content.replacen(old, new, 1), "1 exact match".to_string())),
        n if replace_all => return Ok((content.replace(old, new), format!("{n} exact matches"))),
        n => {
            return Err(format!(
                "`old_string` matches {n} places. Add surrounding lines to make it unique, or \
set `replace_all`."
            ));
        }
    }

    let starts = fuzzy_matches(content, old);
    match starts.as_slice() {
        [] => Err(
            "`old_string` was not found, even ignoring indentation and trailing whitespace. \
Read the file again and copy the text exactly."
                .to_string(),
        ),
        [range] => Ok((
            format!("{}{new}{}", &content[..range.0], &content[range.1..]),
            "1 match ignoring whitespace".to_string(),
        )),
        many => Err(format!(
            "`old_string` was not found exactly and matches {} places ignoring whitespace. \
Copy the text exactly, with more surrounding lines.",
            many.len()
        )),
    }
}

/// Byte ranges of line runs that equal `old` line by line, ignoring leading and trailing
/// whitespace. A range ends after the last line's newline only if `old` ends with one.
fn fuzzy_matches(content: &str, old: &str) -> Vec<(usize, usize)> {
    let needle: Vec<&str> = old.lines().map(str::trim).collect();
    if needle.iter().all(|l| l.is_empty()) {
        return Vec::new();
    }
    // Each line's start, end without the newline, and end with it.
    let mut lines = Vec::new();
    let mut start = 0;
    for line in content.split_inclusive('\n') {
        let end = start + line.len();
        let bare = start + line.trim_end_matches(['\n', '\r']).len();
        lines.push((start, bare, end));
        start = end;
    }

    let mut found = Vec::new();
    for first in 0..lines.len().saturating_sub(needle.len() - 1) {
        let window = &lines[first..first + needle.len()];
        let same = window
            .iter()
            .zip(&needle)
            .all(|(&(s, e, _), want)| content[s..e].trim() == *want);
        if same {
            let last = window[window.len() - 1];
            let end = if old.ends_with('\n') { last.2 } else { last.1 };
            found.push((window[0].0, end));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_unique_exact_match() {
        let (out, note) = apply("a\nb\nc\n", "b\n", "B\n", false).unwrap();
        assert_eq!(out, "a\nB\nc\n");
        assert_eq!(note, "1 exact match");
    }

    #[test]
    fn an_ambiguous_match_needs_replace_all() {
        let err = apply("x x", "x", "y", false).unwrap_err();
        assert!(err.contains("matches 2 places"), "{err}");
        let (out, _) = apply("x x", "x", "y", true).unwrap();
        assert_eq!(out, "y y");
    }

    #[test]
    fn a_missing_match_is_an_error() {
        let err = apply("a\nb\n", "zzz", "y", false).unwrap_err();
        assert!(err.contains("not found"), "{err}");
    }

    #[test]
    fn a_unique_fuzzy_match_is_applied() {
        let content = "fn f() {\n    let a = 1;  \n    let b = 2;\n}\n";
        let (out, note) =
            apply(content, "let a = 1;\nlet b = 2;", "    let c = 3;", false).unwrap();
        assert_eq!(out, "fn f() {\n    let c = 3;\n}\n");
        assert_eq!(note, "1 match ignoring whitespace");

        let (out, _) = apply(content, "  let a = 1;\n  let b = 2;\n", "", false).unwrap();
        assert_eq!(out, "fn f() {\n}\n");
    }

    #[test]
    fn an_ambiguous_fuzzy_match_is_refused() {
        let content = "  a\n  b\n\ta\n\tb\n";
        let err = apply(content, "a\nb", "c", false).unwrap_err();
        assert!(
            err.contains("matches 2 places ignoring whitespace"),
            "{err}"
        );
        let err = apply(content, "a\nb", "c", true).unwrap_err();
        assert!(err.contains("2 places"), "{err}");
    }

    #[test]
    fn edits_a_file_on_disk() {
        let path = super::super::temp_dir().join("f.rs");
        std::fs::write(&path, "hello world\n").unwrap();
        let args = json!({
            "path": path.to_str().unwrap(),
            "old_string": "world",
            "new_string": "bhai",
        });
        let args = parse(&args).unwrap();
        edit_file(&args, &Seen::default()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello bhai\n");
    }

    #[cfg(unix)]
    #[test]
    fn an_edit_keeps_the_mode_and_goes_through_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = super::super::temp_dir();
        let script = dir.join("run.sh");
        std::fs::write(&script, "echo a\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.join("link.sh");
        std::os::unix::fs::symlink(&script, &link).unwrap();
        let args = json!({"path": link, "old_string": "a", "new_string": "b"});
        edit_file(&parse(&args).unwrap(), &Seen::default()).unwrap();
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "echo b\n");
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn refuses_a_file_changed_since_it_was_read() {
        let path = super::super::temp_dir().join("s.rs");
        std::fs::write(&path, "one\n").unwrap();
        let seen = Seen::default();
        let read = super::super::read::Read { seen: seen.clone() };
        let edit = Edit { seen };
        let (_, ok) = read.execute(&json!({"path": path})).await;
        assert!(ok);

        let args =
            |old: &str, new: &str| json!({"path": path, "old_string": old, "new_string": new});
        // Its own edit keeps the stamp current, so a second edit needs no read between.
        let (out, ok) = edit.execute(&args("one", "two")).await;
        assert!(ok, "{out}");
        let (out, ok) = edit.execute(&args("two", "three")).await;
        assert!(ok, "{out}");

        std::fs::write(&path, "three\nfour\n").unwrap();
        let (out, ok) = edit.execute(&args("four", "five")).await;
        assert!(!ok);
        assert!(
            out.contains("changed on disk since it was last read"),
            "{out}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "three\nfour\n");

        let (_, ok) = read.execute(&json!({"path": path})).await;
        assert!(ok);
        let (out, ok) = edit.execute(&args("four", "five")).await;
        assert!(ok, "{out}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_patch_keeps_the_stamp_and_a_link_names_the_same_file() {
        let dir = super::super::temp_dir();
        let path = dir.join("t.rs");
        std::fs::write(&path, "one\n").unwrap();
        let link = dir.join("l.rs");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let seen = Seen::default();
        let read = super::super::read::Read { seen: seen.clone() };
        let patch = super::super::patch::ApplyPatch { seen: seen.clone() };
        let edit = Edit { seen };
        let (_, ok) = read.execute(&json!({"path": link})).await;
        assert!(ok);

        let input = format!(
            "*** Begin Patch\n*** Update File: {}\n-one\n+two\n*** End Patch\n",
            path.display()
        );
        let (out, ok) = patch.execute(&json!({"input": input})).await;
        assert!(ok, "{out}");
        let args = json!({"path": link, "old_string": "two", "new_string": "three"});
        let (out, ok) = edit.execute(&args).await;
        assert!(ok, "{out}");

        std::fs::write(&path, "four\n").unwrap();
        let args = json!({"path": link, "old_string": "four", "new_string": "five"});
        let (out, ok) = edit.execute(&args).await;
        assert!(!ok, "{out}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_never_read_is_not_checked() {
        let dir = super::super::temp_dir();
        let path = dir.join("n.rs");
        std::fs::write(&path, "a\n").unwrap();
        let other = dir.join("other.rs");
        std::fs::write(&other, "x\n").unwrap();
        let seen = Seen::default();
        seen.record(&other);
        let args = json!({"path": path, "old_string": "a", "new_string": "b"});
        edit_file(&parse(&args).unwrap(), &seen).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b\n");
    }

    #[test]
    fn previews_the_edit_without_making_it() {
        let path = super::super::temp_dir().join("p.rs");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let args = json!({
            "path": path.to_str().unwrap(),
            "old_string": "two",
            "new_string": "2",
        });
        assert_eq!(
            Edit::default().preview(&args).unwrap(),
            "@@ -1,3 +1,3 @@\n one\n-two\n+2\n three"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");
        // An edit that would fail has nothing to show.
        let missing = json!({
            "path": path.to_str().unwrap(),
            "old_string": "four",
            "new_string": "4",
        });
        assert_eq!(Edit::default().preview(&missing), None);
    }

    #[cfg(unix)]
    #[test]
    fn previews_nothing_for_a_path_that_is_not_a_regular_file() {
        let args = json!({"path": "/dev/zero", "old_string": "\0", "new_string": "a"});
        assert_eq!(Edit::default().preview(&args), None);
    }

    #[test]
    fn describes_a_short_summary() {
        let args = json!({
            "path": "/tmp/f.rs",
            "old_string": "a\nb",
            "new_string": "c",
            "replace_all": true,
        });
        assert_eq!(
            Edit::default().describe(&args).unwrap(),
            "edit /tmp/f.rs (2 lines -> 1 lines, all matches)"
        );
        let relative = json!({"path": "f.rs", "old_string": "a", "new_string": "b"});
        assert!(
            Edit::default()
                .describe(&relative)
                .unwrap_err()
                .contains("absolute")
        );
    }
}
