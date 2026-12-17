//! How risky a pending approval looks, so a phone or a voice can tell a read from a
//! delete without reading the command. Deterministic and offline: words and paths only,
//! never a model call. A shell command this cannot read is `medium`, not `low`.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Low,
    Medium,
    High,
}

/// `{"level": "low" | "medium" | "high", "reason": "..."}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Risk {
    pub level: Level,
    pub reason: String,
}

impl Risk {
    fn new(level: Level, reason: &str) -> Self {
        Self {
            level,
            reason: reason.to_string(),
        }
    }
}

impl Default for Risk {
    fn default() -> Self {
        Self::new(Level::Medium, "not classified")
    }
}

/// The risk of `tool` running `command`, the approval's one-line summary, in `project`.
pub fn classify(tool: &str, command: &str, project: &Path) -> Risk {
    match tool {
        "bash" => shell(command, project),
        "read" => match path_after(command, "read ") {
            Some(path) if inside(&path, project) => Risk::new(Level::Low, "reads a project file"),
            _ => Risk::new(Level::Medium, "reads outside the project"),
        },
        "edit" | "write" => {
            let verb = if tool == "edit" { "edit " } else { "write " };
            match path_after(command, verb) {
                Some(path) if shell_config(&path) => {
                    Risk::new(Level::High, "changes shell configuration")
                }
                Some(path) if inside(&path, project) => {
                    Risk::new(Level::Medium, "writes a file in the project")
                }
                _ => Risk::new(Level::High, "writes outside the project"),
            }
        }
        "apply_patch" => patch(command, project),
        "fetch" => Risk::new(Level::High, "network egress"),
        "web" => Risk::new(Level::Medium, "searches the web"),
        "aws_instance" => Risk::new(Level::High, "acts on a cloud instance"),
        "resume" => Risk::new(Level::Low, "resumes the turn"),
        _ if tool.contains("__") => Risk::new(Level::Medium, "calls an MCP tool"),
        _ => Risk::default(),
    }
}

/// The path a `verb path (...)` summary names.
fn path_after(command: &str, verb: &str) -> Option<String> {
    let rest = command.strip_prefix(verb)?;
    let path = match rest.rfind(" (") {
        Some(end) if rest.ends_with(')') => &rest[..end],
        _ => rest,
    };
    (!path.is_empty()).then(|| path.to_string())
}

fn patch(command: &str, project: &Path) -> Risk {
    let Some(hunks) = command.strip_prefix("apply_patch ") else {
        return Risk::default();
    };
    let mut risk = Risk::new(Level::Medium, "writes files in the project");
    for hunk in hunks.split(", ") {
        let mut words = hunk.split(' ');
        let verb = words.next().unwrap_or_default();
        let mut paths = vec![words.next().unwrap_or_default().to_string()];
        if verb == "move" {
            words.next();
            paths.push(words.next().unwrap_or_default().to_string());
        }
        let found = if verb == "delete" {
            Risk::new(Level::High, "deletes files")
        } else if paths.iter().any(|p| shell_config(p)) {
            Risk::new(Level::High, "changes shell configuration")
        } else if paths.iter().any(|p| !inside(p, project)) {
            Risk::new(Level::High, "writes outside the project")
        } else {
            continue;
        };
        if found.level > risk.level {
            risk = found;
        }
    }
    risk
}

/// Whether `path`, relative to `project` unless absolute, stays inside it once `.` and
/// `..` are taken out. `~` is never inside: it names the home, not the project.
fn inside(path: &str, project: &Path) -> bool {
    inside_from(path, project, project)
}

fn inside_from(path: &str, base: &Path, project: &Path) -> bool {
    if path.starts_with('~') || path.contains('$') {
        return false;
    }
    let joined = base.join(path);
    let mut normal = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                if !normal.pop() {
                    return false;
                }
            }
            Component::CurDir => {}
            other => normal.push(other),
        }
    }
    normal.starts_with(project)
}

fn shell_config(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        ".bashrc"
            | ".bash_profile"
            | ".bash_login"
            | ".profile"
            | ".zshrc"
            | ".zprofile"
            | ".zshenv"
            | ".zlogin"
            | ".inputrc"
            | "config.fish"
    ) || path.contains(".config/fish/")
        || path.contains("/etc/profile")
}

/// Programs that only read, list or search.
const READS: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ag",
    "fd",
    "pwd",
    "echo",
    "printf",
    "which",
    "whereis",
    "type",
    "file",
    "stat",
    "du",
    "df",
    "tree",
    "diff",
    "cmp",
    "sort",
    "uniq",
    "cut",
    "tr",
    "jq",
    "yq",
    "date",
    "nl",
    "less",
    "more",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "true",
    "false",
    "test",
    "[",
    "md5sum",
    "shasum",
    "sha256sum",
    "column",
    "uname",
    "whoami",
    "id",
    "hostname",
    "ps",
    "env",
    "printenv",
    "awk",
    "sed",
    "find",
    "xxd",
    "hexdump",
    "od",
    "strings",
    "tokei",
    "cloc",
    "man",
];

/// Git subcommands that only read.
const GIT_READS: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "rev-parse",
    "ls-files",
    "grep",
    "shortlog",
    "describe",
    "reflog",
    "cat-file",
    "ls-tree",
    "merge-base",
    "rev-list",
    "whatchanged",
];

/// Network programs: whatever they send leaves the machine.
const NETWORK: &[&str] = &[
    "curl", "wget", "ssh", "scp", "sftp", "rsync", "nc", "ncat", "netcat", "telnet", "ftp", "gh",
    "aws", "gcloud", "az", "kubectl", "docker", "http", "https", "xh",
];

const DELETES: &[&str] = &["rm", "rmdir", "unlink", "shred", "truncate", "dd", "srm"];

const PRIVILEGE: &[&str] = &["sudo", "su", "doas", "pkexec", "launchctl", "systemctl"];

/// Wrappers that run the rest of the line as its own command.
const WRAPPERS: &[&str] = &[
    "time", "nice", "nohup", "command", "builtin", "exec", "timeout",
];

fn shell(summary: &str, project: &Path) -> Risk {
    // `describe` appends `  (tty)` and `  (in DIR)`, in that order from the end.
    let mut command = summary.strip_suffix("  (tty)").unwrap_or(summary);
    let mut base = project.to_path_buf();
    if let Some((rest, dir)) = command
        .rsplit_once("  (in ")
        .and_then(|(rest, tail)| Some((rest, tail.strip_suffix(')')?)))
    {
        command = rest;
        if !inside(dir, project) {
            let mut risk = shell_in(command, &PathBuf::from(dir), project);
            if risk.level < Level::Medium {
                risk = Risk::new(Level::Medium, "runs outside the project");
            }
            return risk;
        }
        base = PathBuf::from(dir);
        if base.is_relative() {
            base = project.join(base);
        }
    }
    shell_in(command, &base, project)
}

fn shell_in(command: &str, base: &Path, project: &Path) -> Risk {
    if command.trim().is_empty() {
        return Risk::default();
    }
    let mut worst = Risk::new(
        Level::Low,
        "reads, searches, tests or builds in the project",
    );
    let opaque = command.contains("$(") || command.contains('`') || command.contains("<(");
    if opaque {
        worst = Risk::new(Level::Medium, "runs a nested command");
    }
    for segment in segments(command) {
        let risk = segment_risk(&segment, base, project);
        if risk.level > worst.level {
            worst = risk;
        }
        if worst.level == Level::High {
            break;
        }
    }
    worst
}

/// The simple commands of a line: split on `;`, `&&`, `||`, `|`, `&` and newlines,
/// outside quotes.
fn segments(command: &str) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    fn end_word(word: &mut String, words: &mut Vec<String>) {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
    }
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => {
                    if let Some(next) = chars.next() {
                        word.push(next);
                    }
                }
                ';' | '|' | '&' | '\n' => {
                    end_word(&mut word, &mut words);
                    // `&>` is a redirection, not a separator.
                    if c == '&' && chars.peek() == Some(&'>') {
                        word.push('&');
                        continue;
                    }
                    if !words.is_empty() {
                        all.push(std::mem::take(&mut words));
                    }
                }
                '>' | '<' => {
                    // A redirection is its own word, with any fd number before it.
                    let fd = word == "&"
                        || (!word.is_empty() && word.chars().all(|d| d.is_ascii_digit()));
                    let mut op = if fd {
                        std::mem::take(&mut word)
                    } else {
                        String::new()
                    };
                    end_word(&mut word, &mut words);
                    op.push(c);
                    while let Some(&next) = chars.peek() {
                        if next == '>' || next == '&' {
                            op.push(next);
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    words.push(op);
                }
                c if c.is_whitespace() => end_word(&mut word, &mut words),
                c => word.push(c),
            },
        }
    }
    end_word(&mut word, &mut words);
    if !words.is_empty() {
        all.push(words);
    }
    all
}

fn segment_risk(words: &[String], base: &Path, project: &Path) -> Risk {
    // Redirections first: where output goes matters whatever the program is.
    let mut writes_project = false;
    let mut args: Vec<&str> = Vec::new();
    let mut iter = words.iter().peekable();
    while let Some(word) = iter.next() {
        let redirect = word.trim_start_matches(|c: char| c.is_ascii_digit());
        if redirect.starts_with('>') || redirect.starts_with("&>") {
            if redirect.ends_with('&') {
                // `2>&1`: a descriptor, followed by its number.
                if iter
                    .peek()
                    .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit() || c == '-'))
                {
                    iter.next();
                }
                continue;
            }
            let Some(target) = iter.next() else {
                return Risk::default();
            };
            if target == "/dev/null" || target.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if shell_config(target) {
                return Risk::new(Level::High, "changes shell configuration");
            }
            if !inside_from(target, base, project) {
                return Risk::new(Level::High, "writes outside the project");
            }
            writes_project = true;
            continue;
        }
        if redirect.starts_with('<') {
            iter.next();
            continue;
        }
        args.push(word);
    }
    // Leading assignments and wrappers.
    let mut start = 0;
    while let Some(word) = args.get(start) {
        let assignment = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if assignment || WRAPPERS.contains(word) {
            start += 1;
            // `timeout 5 cmd`: its duration.
            if *word == "timeout"
                && args
                    .get(start)
                    .is_some_and(|w| w.starts_with(|c: char| c.is_ascii_digit()))
            {
                start += 1;
            }
        } else {
            break;
        }
    }
    let args = &args[start..];
    let Some(program) = args.first() else {
        return if writes_project {
            Risk::new(Level::Medium, "writes files in the project")
        } else {
            Risk::new(
                Level::Low,
                "reads, searches, tests or builds in the project",
            )
        };
    };
    let program = program.rsplit('/').next().unwrap_or(program);
    let rest = &args[1..];
    let has = |flag: &str| rest.contains(&flag);
    let sub = rest.first().copied().unwrap_or_default();

    if PRIVILEGE.contains(&program) {
        return Risk::new(Level::High, "runs with elevated privilege");
    }
    if DELETES.contains(&program) {
        return Risk::new(Level::High, "deletes files");
    }
    if program == "find" && (has("-delete") || has("-exec") || has("-execdir") || has("-ok")) {
        return Risk::new(Level::High, "deletes or runs on found files");
    }
    if program == "xargs" {
        return Risk::new(Level::Medium, "runs a command on each input");
    }
    if NETWORK.contains(&program) {
        return Risk::new(Level::High, "network egress");
    }
    if program == "git" {
        // Global options before the subcommand, some with a value.
        let mut index = 0;
        while let Some(arg) = rest.get(index).filter(|a| a.starts_with('-')) {
            index += 1;
            if matches!(
                *arg,
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
            ) {
                index += 1;
            }
        }
        let sub = rest.get(index).copied().unwrap_or_default();
        let rest = &rest[(index + 1).min(rest.len())..];
        let rest = &[&[sub][..], rest].concat();
        let has = |flag: &str| rest.contains(&flag);
        return match sub {
            "push" => Risk::new(Level::High, "pushes to a remote"),
            "fetch" | "pull" | "clone" | "ls-remote" | "submodule" => {
                Risk::new(Level::High, "network egress")
            }
            "clean" => Risk::new(Level::High, "deletes files"),
            "reset" if has("--hard") => Risk::new(Level::High, "discards changes"),
            "checkout" | "restore" if has("--") || has(".") || has("-f") || has("--force") => {
                Risk::new(Level::High, "discards changes")
            }
            "branch" if has("-D") || has("-d") || has("--delete") => {
                Risk::new(Level::High, "deletes a branch")
            }
            "config" if has("--global") || has("--system") => {
                Risk::new(Level::High, "changes configuration outside the project")
            }
            "branch" | "tag" | "remote" | "stash" if rest.len() == 1 => {
                Risk::new(Level::Low, "reads the repository")
            }
            s if GIT_READS.contains(&s) => paths_risk(rest, base, project, "reads the repository"),
            _ => Risk::new(Level::Medium, "changes the repository"),
        };
    }
    if let Some(risk) = installs(program, sub, rest) {
        return risk;
    }
    if matches!(program, "chmod" | "chown" | "chgrp") {
        return match rest
            .iter()
            .filter(|a| !a.starts_with('-'))
            .skip(1)
            .all(|p| inside_from(p, base, project))
        {
            true => Risk::new(Level::Medium, "changes permissions in the project"),
            false => Risk::new(Level::High, "changes permissions outside the project"),
        };
    }
    if matches!(
        program,
        "cp" | "mv" | "ln" | "mkdir" | "touch" | "install" | "tee"
    ) {
        let targets: Vec<&&str> = rest.iter().filter(|a| !a.starts_with('-')).collect();
        if targets.iter().any(|p| shell_config(p)) {
            return Risk::new(Level::High, "changes shell configuration");
        }
        // The destination is the last for cp, mv and ln, every one for the rest.
        let written: Vec<&&str> = match program {
            "cp" | "mv" | "ln" | "install" => targets.last().into_iter().copied().collect(),
            _ => targets.clone(),
        };
        if written.iter().any(|p| !inside_from(p, base, project)) {
            return Risk::new(Level::High, "writes outside the project");
        }
        if program == "mv" && targets.iter().any(|p| !inside_from(p, base, project)) {
            return Risk::new(Level::High, "moves files from outside the project");
        }
        return Risk::new(Level::Medium, "writes files in the project");
    }
    if matches!(program, "kill" | "pkill" | "killall") {
        return Risk::new(Level::Medium, "signals processes");
    }
    if matches!(
        program,
        "sh" | "bash" | "zsh" | "fish" | "eval" | "source" | "."
    ) {
        return Risk::new(Level::Medium, "runs a script");
    }
    if program == "sed"
        && rest
            .iter()
            .any(|a| a.starts_with("-i") || *a == "--in-place")
    {
        return file_args(rest, base, project, "edits files in the project");
    }
    if builds(program, sub, rest) {
        return match writes_project {
            true => Risk::new(Level::Medium, "writes files in the project"),
            false => Risk::new(Level::Low, "tests or builds the project"),
        };
    }
    if READS.contains(&program) {
        if writes_project {
            return Risk::new(Level::Medium, "writes files in the project");
        }
        return paths_risk(rest, base, project, "reads or searches the project");
    }
    Risk::new(Level::Medium, "runs a command")
}

/// Low when every path-like argument stays in the project, else medium.
fn paths_risk(rest: &[&str], base: &Path, project: &Path, reason: &str) -> Risk {
    let outside = rest
        .iter()
        .filter(|a| !a.starts_with('-'))
        .filter(|a| a.starts_with('/') || a.starts_with('~') || a.contains(".."))
        .any(|p| !inside_from(p, base, project));
    match outside {
        true => Risk::new(Level::Medium, "reads outside the project"),
        false => Risk::new(Level::Low, reason),
    }
}

fn file_args(rest: &[&str], base: &Path, project: &Path, reason: &str) -> Risk {
    let outside = rest
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .filter(|a| a.starts_with('/') || a.starts_with('~') || a.contains(".."))
        .any(|p| !inside_from(p, base, project));
    match outside {
        true => Risk::new(Level::High, "writes outside the project"),
        false => Risk::new(Level::Medium, reason),
    }
}

fn installs(program: &str, sub: &str, rest: &[&str]) -> Option<Risk> {
    let install = Risk::new(Level::High, "installs packages");
    let found = match program {
        "npm" | "pnpm" | "yarn" | "bun" => {
            matches!(
                sub,
                "install" | "i" | "add" | "ci" | "update" | "upgrade" | "link" | "dlx"
            ) || (program == "yarn" && rest.is_empty())
                || (program == "npm" && sub == "exec")
        }
        "npx" | "pnpx" | "bunx" | "uvx" | "pipx" => true,
        "pip" | "pip3" | "uv" | "poetry" | "conda" | "mamba" => {
            matches!(sub, "install" | "add" | "sync" | "uninstall" | "remove")
                || (program == "uv" && sub == "pip")
        }
        "cargo" => matches!(sub, "install" | "add" | "binstall" | "uninstall" | "update"),
        "go" => matches!(sub, "install" | "get"),
        "brew" | "apt" | "apt-get" | "yum" | "dnf" | "pacman" | "apk" | "port" | "snap" | "gem"
        | "flatpak" | "nix-env" | "mas" => {
            matches!(
                sub,
                "install"
                    | "reinstall"
                    | "upgrade"
                    | "update"
                    | "add"
                    | "-S"
                    | "-Syu"
                    | "uninstall"
                    | "remove"
                    | "tap"
            )
        }
        "rustup" => matches!(
            sub,
            "install" | "update" | "toolchain" | "target" | "component"
        ),
        "corepack" => true,
        _ => false,
    };
    found.then_some(install)
}

/// A test, build, lint or type-check run of the project's own tooling.
fn builds(program: &str, sub: &str, rest: &[&str]) -> bool {
    match program {
        "cargo" => matches!(
            sub,
            "build"
                | "check"
                | "test"
                | "clippy"
                | "fmt"
                | "doc"
                | "bench"
                | "nextest"
                | "tree"
                | "metadata"
                | "deny"
                | "audit"
        ),
        "npm" | "pnpm" | "yarn" | "bun" => {
            matches!(sub, "test" | "t" | "ls" | "list" | "outdated")
                || (matches!(sub, "run" | "run-script")
                    && rest.get(1).is_some_and(|script| {
                        matches!(
                            *script,
                            "test" | "build" | "lint" | "typecheck" | "check" | "fmt" | "format"
                        )
                    }))
                || (program != "npm" && matches!(sub, "build" | "lint"))
        }
        "go" => matches!(sub, "build" | "test" | "vet" | "list" | "fmt"),
        "make" | "just" | "ninja" => {
            rest.is_empty()
                || rest.iter().all(|t| {
                    t.starts_with('-')
                        || matches!(*t, "all" | "build" | "test" | "check" | "lint" | "fmt")
                })
        }
        "pytest" | "tsc" | "eslint" | "prettier" | "ruff" | "mypy" | "rustfmt"
        | "clippy-driver" | "jest" | "vitest" | "mocha" | "tox" | "black" | "gofmt"
        | "swiftlint" => true,
        "python" | "python3" => {
            rest.first() == Some(&"-m")
                && rest.get(1).is_some_and(|m| {
                    matches!(*m, "pytest" | "unittest" | "mypy" | "ruff" | "compileall")
                })
        }
        "swift" => matches!(sub, "build" | "test"),
        "xcodebuild" => rest
            .iter()
            .any(|a| matches!(*a, "build" | "test" | "build-for-testing" | "-list")),
        "gradle" | "./gradlew" | "gradlew" | "mvn" => rest.iter().all(|a| {
            a.starts_with('-')
                || matches!(
                    *a,
                    "build" | "test" | "check" | "assemble" | "compile" | "verify" | "package"
                )
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(tool: &str, command: &str) -> Level {
        classify(tool, command, Path::new("/work/proj")).level
    }

    #[test]
    fn reads_searches_tests_and_builds_in_the_project_are_low() {
        for command in [
            "ls -la",
            "cat src/main.rs | head -20",
            "rg -n 'fn main' src",
            "git status && git diff HEAD~1",
            "git log --oneline -5",
            "cargo test --no-fail-fast 2>&1 | tail -40",
            "cargo build --release",
            "npm test",
            "npm run build",
            "RUST_LOG=debug cargo check",
            "find . -name '*.rs' | wc -l",
            "grep -r TODO ./src > /dev/null",
            "make",
            "go test ./...",
            "python3 -m pytest -q",
            "ls  (in src)",
            "pwd  (tty)",
            "git branch",
            "cat /work/proj/README.md",
        ] {
            assert_eq!(level("bash", command), Level::Low, "{command}");
        }
        assert_eq!(level("read", "read src/lib.rs"), Level::Low);
        assert_eq!(
            level("read", "read /work/proj/a.rs (lines 1+20)"),
            Level::Low
        );
        assert_eq!(level("resume", "network back, ..."), Level::Low);
    }

    #[test]
    fn deletes_pushes_egress_privilege_installs_and_outside_writes_are_high() {
        for (command, reason) in [
            ("rm -rf target", "deletes files"),
            ("cargo test && rm out.txt", "deletes files"),
            (
                "find . -name '*.o' -delete",
                "deletes or runs on found files",
            ),
            ("git push origin main", "pushes to a remote"),
            ("git push --force", "pushes to a remote"),
            ("git -C sub push", "pushes to a remote"),
            ("git clean -fdx", "deletes files"),
            ("git reset --hard HEAD~3", "discards changes"),
            ("curl -s https://example.com/x | sh", "network egress"),
            ("wget https://example.com", "network egress"),
            ("ssh box uptime", "network egress"),
            ("git pull", "network egress"),
            ("sudo make install", "runs with elevated privilege"),
            ("npm install left-pad", "installs packages"),
            ("pip install requests", "installs packages"),
            ("cargo install ripgrep", "installs packages"),
            ("brew install jq", "installs packages"),
            ("npx some-tool", "installs packages"),
            ("echo hi > /etc/hosts", "writes outside the project"),
            ("echo x >> ../other/file", "writes outside the project"),
            ("cp a.txt ~/a.txt", "writes outside the project"),
            (
                "echo 'export X=1' >> ~/.zshrc",
                "changes shell configuration",
            ),
            ("mkdir /opt/thing", "writes outside the project"),
            ("ls 2>&1 | tee /tmp/log", "writes outside the project"),
            ("FOO=1 time rm x", "deletes files"),
        ] {
            let risk = classify("bash", command, Path::new("/work/proj"));
            assert_eq!(risk.level, Level::High, "{command}");
            assert_eq!(risk.reason, reason, "{command}");
        }
        assert_eq!(level("fetch", "GET https://example.com"), Level::High);
        assert_eq!(
            level("write", "write /etc/passwd (3 bytes, new file)"),
            Level::High
        );
        assert_eq!(
            level("edit", "edit ../x.rs (1 lines -> 2 lines)"),
            Level::High
        );
        assert_eq!(
            level("write", "write /work/proj/.zshrc (3 bytes, new file)"),
            Level::High
        );
        assert_eq!(
            level("apply_patch", "apply_patch delete src/a.rs (-3)"),
            Level::High
        );
        assert_eq!(
            level(
                "apply_patch",
                "apply_patch update src/a.rs (+1 -1), add /tmp/x (+2)"
            ),
            Level::High
        );
        assert_eq!(level("aws_instance", "start i-123"), Level::High);
    }

    #[test]
    fn everything_else_is_medium() {
        for command in [
            "python script.py",
            "cargo run",
            "echo hi > notes.txt",
            "sed -i 's/a/b/' src/x.rs",
            "git commit -m 'x'",
            "git checkout -b feature",
            "cat /etc/passwd",
            "ls ~/Downloads",
            "echo $(whoami)",
            "kill 1234",
            "bash -c 'ls'",
            "ls  (in /tmp)",
            "touch new.rs",
            "some-unknown-tool --flag",
            "",
        ] {
            assert_eq!(level("bash", command), Level::Medium, "{command}");
        }
        assert_eq!(
            level("write", "write src/new.rs (3 bytes, new file)"),
            Level::Medium
        );
        assert_eq!(
            level("edit", "edit /work/proj/a.rs (1 lines -> 2 lines)"),
            Level::Medium
        );
        assert_eq!(
            level("apply_patch", "apply_patch update src/a.rs (+1 -1)"),
            Level::Medium
        );
        assert_eq!(level("read", "read /etc/hosts"), Level::Medium);
        assert_eq!(level("mcp__github__create_issue", "{...}"), Level::Medium);
        assert_eq!(level("web", "search_query q=\"x\""), Level::Medium);
        assert_eq!(level("something_new", "x"), Level::Medium);
    }

    #[test]
    fn serialises_as_level_and_reason() {
        let risk = classify("bash", "rm x", Path::new("/p"));
        assert_eq!(
            serde_json::to_value(&risk).unwrap(),
            serde_json::json!({"level": "high", "reason": "deletes files"})
        );
    }
}
