//! Inline path completion for the direct Bash prompt. Never evaluates shell input.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Completion {
    last: Option<(String, Instant, String)>,
}

impl Completion {
    pub fn suffix(&mut self, command: &str) -> String {
        if let Some((previous, at, suffix)) = &self.last
            && previous == command
            && at.elapsed() < Duration::from_secs(1)
        {
            return suffix.clone();
        }
        let suffix = std::env::current_dir()
            .ok()
            .and_then(|cwd| {
                complete(
                    command,
                    &cwd,
                    std::env::var_os("HOME").as_deref().map(Path::new),
                )
            })
            .unwrap_or_default();
        self.last = Some((command.into(), Instant::now(), suffix.clone()));
        suffix
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quote {
    Bare,
    Single,
    Double,
}

/// Decode the last shell word while keeping the quoting context at the cursor.
fn word(command: &str) -> Option<(String, Quote, bool)> {
    let mut text = String::new();
    let mut quote = Quote::Bare;
    let mut started = false;
    let mut literal = true;
    let mut tilde = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Quote::Bare, ' ' | '\t' | '\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>') => {
                text.clear();
                started = false;
                literal = true;
                tilde = false;
                continue;
            }
            (Quote::Bare, '#') if !started => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                continue;
            }
            (Quote::Bare, '\'') => quote = Quote::Single,
            (Quote::Single, '\'') => quote = Quote::Bare,
            (Quote::Bare, '"') => quote = Quote::Double,
            (Quote::Double, '"') => quote = Quote::Bare,
            (Quote::Bare, '\\') => {
                let escaped = chars.next()?;
                if escaped == '\n' {
                    continue;
                }
                text.push(escaped);
            }
            (Quote::Double, '\\') if matches!(chars.peek()?, '$' | '`' | '"' | '\\' | '\n') => {
                let escaped = chars.next()?;
                if escaped != '\n' {
                    text.push(escaped);
                }
            }
            (Quote::Bare | Quote::Double, '$' | '`')
            | (Quote::Bare, '*' | '?' | '[' | '{' | '}' | '=') => literal = false,
            (Quote::Bare, '~') if !started => {
                tilde = chars.peek() == Some(&'/');
                literal = tilde;
                text.push(c);
            }
            _ => text.push(c),
        }
        started = true;
    }
    (literal && !text.is_empty()).then_some((text, quote, tilde))
}

fn complete(command: &str, cwd: &Path, home: Option<&Path>) -> Option<String> {
    let (text, quote, tilde) = word(command)?;
    let (parent, prefix) = text.rsplit_once('/').unwrap_or(("", &text));
    let dir = match (tilde, parent) {
        (true, "~") => home?.to_path_buf(),
        (true, _) => home?.join(parent.strip_prefix("~/")?.trim_start_matches('/')),
        (false, "") if text.starts_with('/') => PathBuf::from("/"),
        (false, _) => cwd.join(parent),
    };
    let name = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| {
            name.starts_with(prefix)
                && (prefix.starts_with('.') || !name.starts_with('.'))
                && !name.chars().any(char::is_control)
        })
        .min()?;
    let mut suffix = String::new();
    for c in name.strip_prefix(prefix)?.chars() {
        match quote {
            Quote::Bare if !(c.is_alphanumeric() || "_./-".contains(c)) => suffix.push('\\'),
            Quote::Double if "$`\"\\".contains(c) => suffix.push('\\'),
            Quote::Single if c == '\'' => {
                suffix.push_str("'\\''");
                continue;
            }
            _ => {}
        }
        suffix.push(c);
    }
    if dir.join(name).is_dir() {
        suffix.push('/');
    } else {
        match quote {
            Quote::Bare => {}
            Quote::Single => suffix.push('\''),
            Quote::Double => suffix.push('"'),
        }
    }
    Some(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes_paths_without_evaluating_shell_words() {
        let root =
            std::env::temp_dir().join(format!("bhai-shell-completion-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        for file in [
            "src/main.rs",
            "a space",
            "a's quote",
            "b$d",
            ".hidden",
            "@item",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        let absolute = format!("cat {}/src/ma", root.display());
        let cases = [
            ("ls sr", Some("c/")),
            ("ls src", Some("/")),
            ("cat src/ma", Some("in.rs")),
            ("cat ./src/ma", Some("in.rs")),
            ("cat ~/src/ma", Some("in.rs")),
            (absolute.as_str(), Some("in.rs")),
            ("cat a", Some("\\ space")),
            ("cat a\\ sp", Some("ace")),
            ("cat 'a sp", Some("ace'")),
            ("cat 'a\"nothing", None),
            ("cat 'a\\'", None),
            ("cat 'a'\\'s", Some("\\ quote")),
            ("cat \"b", Some("\\$d\"")),
            ("cat .h", Some("idden")),
            ("cat @i", Some("tem")),
            ("echo ok; cat src/ma", Some("in.rs")),
            ("cat src/main.rs", Some("")),
            ("cat ", None),
            ("cat $HOME/src/ma", None),
            ("cat src/*", None),
            ("cat # src/ma", None),
        ];
        let results = cases.map(|(command, _)| complete(command, &root, Some(&root)));
        std::fs::remove_dir_all(&root).unwrap();
        for ((command, expected), result) in cases.into_iter().zip(results) {
            assert_eq!(result.as_deref(), expected, "{command}");
        }
    }
}
