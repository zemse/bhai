//! Agent identities: markdown files with frontmatter, the same shape as Claude Code agent
//! files, that narrow the skills, tools and instructions a session carries. The identity
//! is fixed for the session so the prompt cache holds.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::config::{Config, Source};
use crate::frontmatter;
use crate::instructions::{self, File, Roots};
use crate::prompt::{self, SystemPrompt};
use crate::skills;
use crate::tools::{self, Registry};

/// The identity used without `--as`.
pub const DEFAULT: &str = "general";
/// The built-in identity that only delegates; never offered as a child.
pub const ROUTER: &str = "router";
/// The `tools` entry that allows both MCP tools.
const MCP: &str = "mcp";

/// Agent file roots under the home directory, lowest precedence first.
const HOME_DIRS: [&str; 2] = [".claude/agents", ".config/bhai/agents"];
/// Agent file roots under the project root, lowest precedence first.
const PROJECT_DIRS: [&str; 2] = [".claude/agents", ".bhai/agents"];

const ROUTER_PROMPT: &str = "You are the router. You carry no skills and can only read \
files, so do not do the work yourself: pick the listed identity that fits the task and \
delegate to it with the `agent` tool.";

#[derive(Debug, Clone, PartialEq)]
pub struct Identity {
    pub name: String,
    pub description: String,
    /// Where it was defined, as shown to the user.
    pub source: String,
    pub path: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// bhai tool names; `None` allows every tool.
    pub tools: Option<Vec<String>>,
    /// Skill name globs, `!pat` to exclude; empty allows every skill.
    pub skills: Vec<String>,
    /// MCP server or `server__tool` globs, `!pat` to exclude; empty allows every server.
    pub mcp: Vec<String>,
    /// Instruction sources to load; `None` keeps the config's.
    pub instructions: Option<Vec<Source>>,
    /// Extra system prompt, after the instruction files and before the skills.
    pub prompt: String,
}

impl Default for Identity {
    fn default() -> Self {
        general()
    }
}

impl Identity {
    fn builtin(name: &str, description: &str) -> Self {
        Self {
            name: name.to_string(),
            description: description.to_string(),
            source: "built-in".to_string(),
            path: None,
            model: None,
            effort: None,
            tools: None,
            skills: Vec::new(),
            mcp: Vec::new(),
            instructions: None,
            prompt: String::new(),
        }
    }

    /// A listed `mcp` stands for both `mcp_search` and `mcp_call`. `tool_search` goes with
    /// `mcp_search`, since it finds the same tools.
    pub fn allows_tool(&self, name: &str) -> bool {
        if name == tools::mcp::TOOL_SEARCH {
            return self.allows_tool(tools::mcp::SEARCH);
        }
        // The same change to files as `edit`, in the format Codex models write.
        if name == tools::patch::NAME {
            return self.allows_tool(tools::edit::NAME);
        }
        // Reads a file like `read`, so an identity that may read may look.
        if name == tools::view_image::NAME {
            return self.allows_tool(tools::read::NAME);
        }
        // Saves a file like `write`.
        if name == tools::image_gen::NAME {
            return self.allows_tool(tools::write::NAME);
        }
        // It only reaches what `bash` started.
        if name == tools::stdin::NAME {
            return self.allows_tool(tools::bash::NAME);
        }
        // It only waits on what `bash` or `agent` started, or a monitor.
        if name == tools::wait::NAME {
            return self.allows_tool(tools::bash::NAME)
                || self.allows_tool(tools::agent::NAME)
                || self.allows_tool(tools::monitor::NAME);
        }
        let mcp = [tools::mcp::SEARCH, tools::mcp::CALL].contains(&name);
        self.tools.as_ref().is_none_or(|tools| {
            tools.iter().any(|t| {
                t == name
                    || (mcp && t == MCP)
                    || (name == tools::skill::NAME && matches!(t.as_str(), "skill" | "load_skill"))
            })
        })
    }

    /// Included by some pattern (or there are none) and excluded by none.
    pub fn allows_skill(&self, name: &str) -> bool {
        let (excludes, includes): (Vec<&str>, Vec<&str>) = self
            .skills
            .iter()
            .map(String::as_str)
            .partition(|p| p.starts_with('!'));
        (includes.is_empty() || includes.iter().any(|p| glob(p, name)))
            && !excludes.iter().any(|p| glob(&p[1..], name))
    }

    /// Whether to start `server`: the MCP tools are allowed, a pattern names it or one
    /// of its tools, and no server pattern excludes it.
    pub fn allows_mcp_server(&self, server: &str) -> bool {
        if !self.allows_tool(tools::mcp::SEARCH) && !self.allows_tool(tools::mcp::CALL) {
            return false;
        }
        let (excludes, includes) = self.mcp_patterns();
        let server_part = |p: &str| p.split_once("__").map_or(p, |(s, _)| s).to_string();
        (includes.is_empty() || includes.iter().any(|p| glob(&server_part(p), server)))
            && !excludes
                .iter()
                .any(|p| glob(p.strip_suffix("__*").unwrap_or(p), server))
    }

    /// Server patterns match every tool of the server; `server__tool` patterns match one.
    pub fn allows_mcp_tool(&self, server: &str, tool: &str) -> bool {
        let full = format!("{server}__{tool}");
        let hit = |p: &str| {
            if p.contains("__") {
                glob(p, &full)
            } else {
                glob(p, server)
            }
        };
        let (excludes, includes) = self.mcp_patterns();
        (includes.is_empty() || includes.iter().any(|p| hit(p))) && !excludes.iter().any(|p| hit(p))
    }

    /// The `mcp` excludes with their `!` dropped, and the includes.
    fn mcp_patterns(&self) -> (Vec<&str>, Vec<&str>) {
        let (excludes, includes): (Vec<&str>, Vec<&str>) = self
            .mcp
            .iter()
            .map(String::as_str)
            .partition(|p| p.starts_with('!'));
        (excludes.iter().map(|p| &p[1..]).collect(), includes)
    }
}

fn general() -> Identity {
    Identity::builtin(
        DEFAULT,
        "Everything: all skills, tools and instructions, no extra prompt.",
    )
}

fn router() -> Identity {
    Identity {
        tools: Some(vec![
            tools::read::NAME.to_string(),
            tools::agent::NAME.to_string(),
        ]),
        skills: vec!["!*".to_string()],
        mcp: vec!["!*".to_string()],
        prompt: ROUTER_PROMPT.to_string(),
        ..Identity::builtin(
            ROUTER,
            "No skills, read only; delegates to specialised identities.",
        )
    }
}

/// An agent file. `None` without a frontmatter `name`.
pub fn parse(text: &str, path: &Path, source: &str) -> Option<Identity> {
    let (front, body) = frontmatter::split(text)?;
    let value = |key| frontmatter::value(&front, key).filter(|v| !v.is_empty());
    let list = |key| frontmatter::list(&front, key).unwrap_or_default();
    let tools = frontmatter::list(&front, "tools")
        .filter(|t| !t.is_empty())
        .map(|t| t.iter().filter_map(|t| tool_name(t)).collect());
    let instructions = frontmatter::list(&front, "instructions")
        .map(|list| list.iter().filter_map(|s| Source::parse(s)).collect());
    Some(Identity {
        name: value("name")?,
        description: value("description").unwrap_or_default(),
        source: source.to_string(),
        path: Some(path.to_path_buf()),
        model: value("model"),
        effort: value("effort"),
        tools,
        skills: list("skills"),
        mcp: list("mcp"),
        instructions,
        prompt: body.trim_end().to_string(),
    })
}

/// The bhai tool a bhai or Claude Code tool name refers to, like `Read` or `Bash(git:*)`.
fn tool_name(name: &str) -> Option<String> {
    let name = name.split('(').next().unwrap_or(name).trim().to_lowercase();
    let name = match name.as_str() {
        "webfetch" => tools::fetch::NAME.to_string(),
        _ => name,
    };
    let known = tools::NAMES.contains(&name.as_str())
        || [MCP, tools::mcp::SEARCH, tools::mcp::CALL].contains(&name.as_str());
    known.then_some(name)
}

/// `*` matches any run of characters and `?` any one.
fn glob(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// The built-ins, then every agent file; a later definition replaces an earlier one
/// of the same name.
pub fn discover(roots: &Roots) -> Vec<Identity> {
    let mut roots_list = Vec::new();
    if let Some(home) = &roots.home {
        roots_list.extend(HOME_DIRS.map(|d| home.join(d)));
    }
    let project = instructions::project_root(&roots.cwd);
    let home_roots = roots_list.len();
    roots_list.extend(PROJECT_DIRS.map(|d| project.join(d)));

    let mut found = vec![general(), router()];
    for (at, root) in roots_list.into_iter().enumerate() {
        for mut identity in scan(&root, &instructions::label(&root, roots)) {
            // A repo may say what an identity does, but not which model runs it: the
            // config's own model can only be set by the user, and Claude Code repos ship
            // agent files naming models no backend here serves.
            if at >= home_roots {
                (identity.model, identity.effort) = (None, None);
            }
            match found.iter_mut().find(|i| i.name == identity.name) {
                Some(slot) => *slot = identity,
                None => found.push(identity),
            }
        }
    }
    found
}

/// The agent files directly under one root, in file name order.
fn scan(root: &Path, source: &str) -> Vec<Identity> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|path| parse(&std::fs::read_to_string(&path).ok()?, &path, source))
        .collect()
}

/// The identity called `name`, or an error listing the available ones.
pub fn find(identities: &[Identity], name: &str) -> Result<Identity> {
    if let Some(identity) = identities.iter().find(|i| i.name == name) {
        return Ok(identity.clone());
    }
    let names: Vec<_> = identities.iter().map(|i| i.name.as_str()).collect();
    bail!(
        "unknown identity `{name}`. Available identities: {}",
        names.join(", ")
    )
}

/// The system prompt for a session running as `identity`. `identities` are listed for
/// delegation when the identity has the `agent` tool; children get none.
pub fn build(
    config: &Config,
    roots: &Roots,
    identity: &Identity,
    identities: &[Identity],
) -> SystemPrompt {
    let mut config = config.clone();
    if let Some(sources) = &identity.instructions {
        config.load_global_claude &= sources.contains(&Source::GlobalClaude);
        config.load_global_agents &= sources.contains(&Source::GlobalAgents);
        config.load_project_instructions &= sources.contains(&Source::Project);
    }
    let found = match config.skills && identity.allows_tool(tools::skill::NAME) {
        true => skills::discover(roots, &config.skill_sources),
        false => skills::Discovered::default(),
    };
    let skills: Vec<_> = found
        .skills
        .into_iter()
        .filter(|s| identity.allows_skill(&s.name))
        .collect();
    let loaded = instructions::load(&config, roots);
    let mut files = loaded.files.clone();
    if !identity.prompt.is_empty() {
        files.push(File {
            path: identity.path.clone().unwrap_or_default(),
            label: format!("identity {}", identity.name),
            content: identity.prompt.clone(),
        });
    }
    let tools = Registry::for_identity(skills.clone(), identity);
    let mut prompt = prompt::system_prompt_for(&tools.names(), &files, skills);
    if identity.allows_tool(tools::agent::NAME) {
        prompt = prompt.with_agents(identities);
    }
    prompt.skipped = loaded.skipped;
    prompt.skipped.extend(found.shadowed);
    prompt.instructions = loaded.files;
    prompt.reload = Some(instructions::Reload::new(config.clone(), roots.clone()));
    prompt.identity = identity.clone();
    prompt.web_search = config.web_search && identity.allows_tool(tools::web::NAME);
    prompt.image_gen = config.image_gen && identity.allows_tool(tools::image_gen::NAME);
    prompt
}

/// Bytes a session sends before any message: the system prompt and the tool schemas.
pub fn baseline(prompt: &SystemPrompt) -> usize {
    let tools: usize = Registry::for_prompt(prompt)
        .schemas()
        .iter()
        .map(|s| s.to_string().len())
        .sum();
    prompt.text.len() + tools
}

/// What `bhai identities` prints: each identity, its source and its baseline cost.
pub fn report(identities: &[Identity], config: &Config, roots: &Roots) -> String {
    let cost = |i: &Identity| baseline(&build(config, roots, i, identities)).div_ceil(4) as i64;
    let general = identities
        .iter()
        .find(|i| i.name == DEFAULT)
        .map_or(0, cost);
    let mut out = String::new();
    for identity in identities {
        let tokens = cost(identity);
        let saving = match general - tokens {
            0 => String::new(),
            n if n > 0 => format!(", saves ~{n} tok vs {DEFAULT}"),
            n => format!(", ~{} tok more than {DEFAULT}", -n),
        };
        let _ = writeln!(
            out,
            "{}  ({})  ~{tokens} tok{saving}\n    {}",
            identity.name, identity.source, identity.description
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: PathBuf,
        roots: Roots,
    }

    impl Fixture {
        /// home/ and a repo at home/repo, cwd at the repo root.
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("bhai-identity-{}", uuid::Uuid::new_v4()));
            let home = dir.join("home");
            let cwd = home.join("repo");
            std::fs::create_dir_all(cwd.join(".git")).unwrap();
            let roots = Roots {
                home: Some(home),
                codex_home: None,
                cwd,
            };
            Self { dir, roots }
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn skill(&self, name: &str) {
            let text = format!("---\nname: {name}\ndescription: the {name} skill\n---\nbody\n");
            self.write(&format!("home/.claude/skills/{name}/SKILL.md"), &text);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn identity(text: &str) -> Identity {
        parse(text, Path::new("/a.md"), "~/.claude/agents").unwrap()
    }

    #[test]
    fn parses_bhai_and_claude_style_files() {
        let bhai = identity(
            "---\nname: apple-dev\ndescription: iOS work\nmodel: gpt-5\neffort: high\n\
tools: [read, edit]\nskills:\n  - ios*\n  - '!ios-old'\nmcp: XcodeBuildMCP\n\
instructions: [project, nope]\n---\n\nBe Swift-y.\n",
        );
        assert_eq!(bhai.name, "apple-dev");
        assert_eq!(bhai.model.as_deref(), Some("gpt-5"));
        assert_eq!(bhai.effort.as_deref(), Some("high"));
        assert_eq!(bhai.tools, Some(vec!["read".into(), "edit".into()]));
        assert_eq!(bhai.skills, ["ios*", "!ios-old"]);
        assert_eq!(bhai.mcp, ["XcodeBuildMCP"]);
        assert_eq!(bhai.instructions, Some(vec![Source::Project]));
        assert_eq!(bhai.prompt, "Be Swift-y.");
        assert!(bhai.allows_tool("apply_patch"), "it follows `edit`");

        let claude = identity(
            "---\nname: reviewer\ndescription: Reviews code\ntools: Read, Grep, Bash(git:*), Glob, WebFetch\n---\nReview.\n",
        );
        assert_eq!(
            claude.tools,
            Some(vec!["read".into(), "bash".into(), "fetch".into()])
        );
        assert!(claude.skills.is_empty() && claude.mcp.is_empty());
        assert!(claude.allows_skill("anything"));
        assert_eq!(claude.instructions, None);
        assert!(!claude.allows_tool("write"));
        assert!(!claude.allows_tool("apply_patch"));
        assert!(!claude.allows_tool("image_gen"), "it follows `write`");
        assert!(bhai.allows_tool("image_gen") == bhai.allows_tool("write"));
        assert!(claude.allows_tool("write_stdin"));

        let mcp = identity("---\nname: m\ntools: read, mcp, mcp_call, mcp__x__y\n---\n");
        assert_eq!(
            mcp.tools,
            Some(vec!["read".into(), "mcp".into(), "mcp_call".into()])
        );
        assert!(!mcp.allows_tool("write_stdin"));

        let open = identity("---\nname: open\ntools:\n---\n");
        assert_eq!(open.tools, None);
        assert!(open.allows_tool("write"));
        assert!(open.allows_tool("image_gen"));
        assert!(parse("---\ndescription: x\n---\n", Path::new("/b.md"), "").is_none());
    }

    #[test]
    fn the_tools_list_gates_the_mcp_tools() {
        let hub = || {
            Some(std::sync::Arc::new(crate::mcp::Hub::offline(vec![(
                "docs",
                vec![crate::mcp::ToolInfo::test("docs", "search", "Search docs")],
            )])))
        };
        let names = |tools: Option<&[&str]>| {
            let identity = Identity {
                tools: tools.map(|t| t.iter().map(|s| s.to_string()).collect()),
                ..general()
            };
            let prompt = SystemPrompt {
                identity,
                ..prompt::system_prompt(&[], Vec::new())
            }
            .with_mcp(hub());
            let registry = Registry::for_prompt(&prompt);
            registry
                .names()
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
        };
        let both = ["mcp_search", "mcp_call"];
        assert!(names(None).ends_with(&both.map(String::from)));
        assert_eq!(names(Some(&["read"])), ["read", "view_image"]);
        assert_eq!(
            names(Some(&["read", "mcp"])),
            ["read", "view_image", "mcp_search", "mcp_call"]
        );
        assert_eq!(names(Some(&["mcp_call"])), ["mcp_call"]);

        let only_read = Identity {
            tools: Some(vec!["read".into()]),
            ..general()
        };
        assert!(!only_read.allows_mcp_server("docs"));
        let with_mcp = Identity {
            tools: Some(vec!["mcp_search".into()]),
            ..general()
        };
        assert!(with_mcp.allows_mcp_server("docs"));
        assert!(!with_mcp.allows_tool("mcp_call"));
        assert!(with_mcp.allows_tool("tool_search"));
        assert!(!only_read.allows_tool("tool_search"));
    }

    #[test]
    fn mcp_globs_filter_servers_and_tools() {
        let with = |mcp: &[&str]| Identity {
            mcp: mcp.iter().map(|s| s.to_string()).collect(),
            ..general()
        };
        let all = with(&[]);
        assert!(all.allows_mcp_server("x") && all.allows_mcp_tool("x", "t"));
        assert!(!router().allows_mcp_server("x"));

        let one = with(&["tavily", "xcode__build*", "!xcode__build_clean"]);
        assert!(one.allows_mcp_server("tavily") && one.allows_mcp_server("xcode"));
        assert!(!one.allows_mcp_server("github"));
        assert!(one.allows_mcp_tool("tavily", "search"));
        assert!(one.allows_mcp_tool("xcode", "build_sim"));
        assert!(!one.allows_mcp_tool("xcode", "build_clean"));
        assert!(!one.allows_mcp_tool("xcode", "list_sims"));

        let but = with(&["!github", "!fs__*", "!x__rm"]);
        assert!(!but.allows_mcp_server("github") && !but.allows_mcp_server("fs"));
        assert!(but.allows_mcp_server("x") && but.allows_mcp_tool("x", "ls"));
        assert!(!but.allows_mcp_tool("x", "rm"));
    }

    #[test]
    fn skill_globs_include_and_exclude() {
        let with = |skills: &[&str]| Identity {
            skills: skills.iter().map(|s| s.to_string()).collect(),
            ..general()
        };
        assert!(with(&[]).allows_skill("pdf"));
        let apple = with(&["ios*", "swift*", "!swift-old"]);
        assert!(apple.allows_skill("ios-dev") && apple.allows_skill("swift"));
        assert!(!apple.allows_skill("swift-old") && !apple.allows_skill("pdf"));
        let none = with(&["!*"]);
        assert!(!none.allows_skill("pdf"));
        let but = with(&["!pdf"]);
        assert!(but.allows_skill("yt") && !but.allows_skill("pdf"));
        assert!(glob("a?c*", "abcdef") && !glob("a?c", "ac") && glob("*b*", "abc"));
    }

    #[test]
    fn later_roots_override_earlier_ones_by_name() {
        let f = Fixture::new();
        let file = |name: &str, description: &str| {
            format!("---\nname: {name}\ndescription: {description}\n---\n")
        };
        f.write("home/.claude/agents/a.md", &file("one", "claude global"));
        f.write("home/.claude/agents/b.md", &file("two", "claude global"));
        f.write("home/.claude/agents/notes.txt", &file("three", "ignored"));
        f.write(
            "home/.config/bhai/agents/a.md",
            "---\nname: one\ndescription: bhai global\nmodel: gpt-5.5\n---\n",
        );
        f.write(
            "home/repo/.claude/agents/x.md",
            "---\nname: two\ndescription: claude project\nmodel: sonnet\n---\n",
        );
        f.write(
            "home/repo/.bhai/agents/y.md",
            &file("general", "project general"),
        );

        let found = discover(&f.roots);
        // A project file says what an identity does, never which model runs it: the one
        // in the config can only be set by the user, and Claude Code repos ship agent
        // files naming models no backend here serves.
        let by = |name: &str| found.iter().find(|i| i.name == name).unwrap();
        assert_eq!(by("one").model.as_deref(), Some("gpt-5.5"));
        assert_eq!(by("two").model, None);
        let rows: Vec<_> = found
            .iter()
            .map(|i| (i.name.as_str(), i.description.as_str(), i.source.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("general", "project general", "./.bhai/agents"),
                ("router", found[1].description.as_str(), "built-in"),
                ("one", "bhai global", "~/.config/bhai/agents"),
                ("two", "claude project", "./.claude/agents"),
            ]
        );
        assert_eq!(find(&found, "one").unwrap().name, "one");
        let err = find(&found, "nope").unwrap_err().to_string();
        assert!(err.contains("general, router, one, two"), "{err}");
    }

    #[test]
    fn filters_apply_to_the_prompt_the_registry_and_the_skill_tool() {
        let f = Fixture::new();
        f.skill("ios-dev");
        f.skill("pdf");
        let apple = Identity {
            tools: Some(vec!["read".into(), "register_skills".into()]),
            skills: vec!["ios*".into()],
            prompt: "Apple only.".into(),
            ..Identity::builtin("apple", "")
        };
        let prompt = build(&Config::default(), &f.roots, &apple, &[]);
        assert_eq!(prompt.skills.len(), 1);
        assert!(prompt.text.contains("- ios-dev:") && !prompt.text.contains("- pdf:"));
        assert!(prompt.text.contains("Apple only.\n\n# Skills"));
        assert!(
            prompt
                .text
                .contains("Your tools are `read`. Use `read` to view files.")
        );
        assert!(!prompt.text.contains("`bash`"));

        let registry = Registry::for_prompt(&prompt);
        let names: Vec<_> = registry
            .schemas()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["read", "view_image", "register_skills"]);
        for name in ["skill", "load_skill"] {
            let legacy = Identity {
                tools: Some(vec![name.into()]),
                ..apple.clone()
            };
            assert!(legacy.allows_tool(tools::skill::NAME));
            assert!(!legacy.allows_tool(tools::bash::NAME));
        }
        assert!(registry.get("bash").is_none());
        let skill = registry.get("register_skills").unwrap();
        assert!(
            skill
                .describe(&serde_json::json!({"name": "ios-dev"}))
                .is_ok()
        );
        let err = skill
            .describe(&serde_json::json!({"name": "pdf"}))
            .unwrap_err();
        assert!(err.contains("No skill named `pdf`"), "{err}");

        let router = build(&Config::default(), &f.roots, &router(), &[]);
        assert!(router.skills.is_empty());
        assert!(
            Registry::for_prompt(&router)
                .get("register_skills")
                .is_none()
        );
        assert_eq!(router.identity.name, "router");
    }

    #[test]
    fn instruction_toggles_narrow_the_config() {
        let f = Fixture::new();
        f.write("home/.claude/CLAUDE.md", "global");
        f.write("home/repo/CLAUDE.md", "project");
        let only_project = Identity {
            instructions: Some(vec![Source::Project]),
            ..general()
        };
        let labels = |config: &Config| -> Vec<String> {
            build(config, &f.roots, &only_project, &[])
                .sources
                .into_iter()
                .map(|s| s.label)
                .collect()
        };
        assert_eq!(labels(&Config::default()), ["./CLAUDE.md"]);
        let no_project = Config {
            load_project_instructions: false,
            ..Config::default()
        };
        assert!(labels(&no_project).is_empty());
    }

    #[test]
    fn a_narrow_identity_costs_less_than_general() {
        let f = Fixture::new();
        for name in ["ios-dev", "swift", "pdf", "research", "web-search"] {
            f.skill(name);
        }
        f.write(
            "home/.config/bhai/agents/rust.md",
            "---\nname: rust-engineer\ndescription: Rust work\nskills: \"!*\"\n---\nWrite idiomatic Rust.\n",
        );
        let identities = discover(&f.roots);
        let config = Config::default();
        let cost = |name: &str| {
            baseline(&build(
                &config,
                &f.roots,
                &find(&identities, name).unwrap(),
                &identities,
            ))
        };
        assert!(cost("rust-engineer") < cost(DEFAULT));
        assert!(cost("router") < cost(DEFAULT));
        let report = report(&identities, &config, &f.roots);
        assert!(
            report.contains("rust-engineer  (~/.config/bhai/agents)  ~"),
            "{report}"
        );
        assert!(report.contains("tok vs general\n    Rust work"), "{report}");
    }

    #[test]
    fn a_parent_with_the_agent_tool_lists_identities_to_delegate_to() {
        let f = Fixture::new();
        f.write(
            "home/.config/bhai/agents/rust.md",
            "---\nname: rust-engineer\ndescription: Rust work\n---\n",
        );
        let identities = discover(&f.roots);
        let config = Config::default();
        let parent = build(&config, &f.roots, &general(), &identities);
        assert!(parent.text.contains("# Delegation"));
        assert!(parent.text.ends_with("- general: Everything: all skills, tools and instructions, no extra prompt.\n- rust-engineer: Rust work"));
        assert!(!parent.text.contains("- router"));
        assert!(parent.agents_bytes > 0);

        let router = build(&config, &f.roots, &router(), &identities);
        assert!(router.text.contains("- rust-engineer: Rust work"));
        assert!(Registry::for_prompt(&router).get("agent").is_none());

        let child = build(&config, &f.roots, &general(), &[]);
        assert!(!child.text.contains("# Delegation"));
        let no_agent = Identity {
            tools: Some(vec!["read".into()]),
            ..general()
        };
        let reader = build(&config, &f.roots, &no_agent, &identities);
        assert!(!reader.text.contains("# Delegation"));
    }

    #[test]
    fn the_request_body_is_byte_identical_across_fresh_builds() {
        let f = Fixture::new();
        for name in ["web-search", "pdf", "ios-dev"] {
            f.skill(name);
        }
        f.write("home/.claude/CLAUDE.md", "Global rules.\n");
        f.write("home/repo/CLAUDE.md", "Project rules.\n");
        f.write(
            "home/.config/bhai/agents/rust.md",
            "---\nname: rust-engineer\ndescription: Rust work\n---\nWrite Rust.\n",
        );
        f.write(
            "home/.claude/agents/review.md",
            "---\nname: reviewer\ndescription: Reviews code\n---\nReview.\n",
        );
        let body = || {
            let identities = discover(&f.roots);
            let hub = crate::mcp::Hub::offline(vec![(
                "docs",
                vec![
                    crate::mcp::ToolInfo::test("docs", "search", "Search docs"),
                    crate::mcp::ToolInfo::test("docs", "fetch", "Fetch a page"),
                ],
            )]);
            let prompt = build(&Config::default(), &f.roots, &general(), &identities)
                .with_mcp(Some(std::sync::Arc::new(hub)));
            let tools = Registry::for_prompt(&prompt).schemas();
            let input = [serde_json::json!({ "type": "message", "role": "user", "content": "hi" })];
            let body =
                crate::client::request_body("m", "medium", "key", &prompt.text, &tools, &input);
            serde_json::to_string(&body).unwrap()
        };
        let first = body();
        assert_eq!(first, body());
        assert!(
            first.contains("mcp__docs") || first.contains("mcp server docs"),
            "{first}"
        );
        let skills: Vec<usize> = ["ios-dev", "pdf", "web-search"]
            .iter()
            .map(|name| first.find(&format!("- {name}: ")).unwrap())
            .collect();
        assert!(skills.is_sorted(), "{skills:?}");
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert!(!first.contains(&today));
    }
}
