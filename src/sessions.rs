//! Saved sessions: each session's history as append-only JSONL under
//! `.bhai/sessions/<id>.jsonl`, a header line first, so `--resume` can continue it.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Where sessions live, under the project root.
pub const DIR: &str = ".bhai/sessions";

/// State and scratch files owned by one saved session.
pub fn state_dir(cwd: &Path, session: &str) -> PathBuf {
    cwd.join(DIR).join(session)
}

/// Read the user-set name independently of the conversation history.
pub fn read_name(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Replace the user-set name without leaving a partial value on disk.
pub fn write_name(path: &Path, name: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        private_dir(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    private_write(&temporary, &serde_json::to_string(name)?)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

/// Diagnostics owned by one session, including its children.
pub fn debug_dir(cwd: &Path, session: &str) -> PathBuf {
    state_dir(cwd, session).join("debug")
}

/// Temporary working files owned by one session.
pub fn scratch_dir(cwd: &Path, session: &str) -> PathBuf {
    state_dir(cwd, session).join("scratch")
}

/// Create `dir` and everything above it, reachable only by the user on unix. What bhai
/// writes is what a session read, wrote and was told; the default umask would leave it
/// readable by everyone with an account on the machine.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

/// Open `path` for appending, creating it readable only by the user. A file that already
/// exists keeps the mode it has.
pub fn private_append(path: &Path) -> std::io::Result<std::fs::File> {
    crate::privacy::writable()?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

/// Write `contents` to `path`, creating it readable only by the user.
pub fn private_write(path: &Path, contents: &str) -> std::io::Result<()> {
    crate::privacy::writable()?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents.as_bytes())
}
/// Characters of the first user message `bhai sessions` shows.
const FIRST_CHARS: usize = 60;

/// The first line of a session file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Header {
    pub session: String,
    pub identity: String,
    pub model: String,
    pub effort: String,
    pub cwd: PathBuf,
    pub created: DateTime<Local>,
    pub version: String,
    /// Fingerprint of the model, instructions and tools; see [`prefix`].
    #[serde(default)]
    pub prefix: String,
    /// The prompt cache key, when it is not the session id: a `/fork` keeps the one it
    /// was copied from, so its first call reads the cached prefix they share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
}

impl Header {
    pub fn new(session: &str, identity: &str, model: &str, effort: &str, cwd: &Path) -> Self {
        Self {
            session: session.to_string(),
            identity: identity.to_string(),
            model: model.to_string(),
            effort: effort.to_string(),
            cwd: cwd.to_path_buf(),
            created: Local::now(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            prefix: String::new(),
            cache_key: None,
        }
    }
}

/// sha256 of what the cached prefix is made of, so a resume can tell it changed.
pub fn prefix(model: &str, instructions: &str, tools: &[Value]) -> String {
    let mut hasher = Sha256::new();
    for part in [
        model,
        instructions,
        &Value::from(tools.to_vec()).to_string(),
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// The file for session `id` under `dir`.
pub fn path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.jsonl"))
}

/// Appends history items to one session file. The header is written with the first
/// item, so a session that never got a message leaves no file.
pub struct Writer {
    path: PathBuf,
    pub header: Header,
    /// The id of the last record written.
    last: Option<String>,
    /// Where child transcripts of this session go.
    children: PathBuf,
    /// The session file, locked and appended to for as long as this writer lives. It
    /// opens with the first record, which is also when the header goes out.
    file: Option<std::fs::File>,
    /// The `/goal` as last recorded, which a resume picks up.
    pub goal: Option<crate::goal::Goal>,
    /// The `update_plan` checklist as last recorded, which a resume shows again.
    pub plan: Option<crate::plan::Plan>,
    /// The `update_notes` notes as last recorded, which a resume keeps.
    pub notes: Option<String>,
    /// Source-backed judge authorization, saved independently of history compaction.
    pub authorization: Option<crate::judge::authorization::Memory>,
    /// For a resumed session, when it last recorded an item, which is about when its
    /// last call went out.
    pub last_written: Option<std::time::SystemTime>,
}

/// The record of a compaction whose `items` replace the history so far.
fn compaction(stage: &str, before: u64, after: u64, items: &[Value]) -> Value {
    json!({
        "type": "compaction",
        "stage": stage,
        "before": before,
        "after": after,
        "items": items,
    })
}

impl Writer {
    pub fn create(dir: &Path, header: Header) -> Self {
        Self {
            path: path(dir, &header.session),
            children: dir.join(&header.session),
            header,
            last: None,
            file: None,
            goal: None,
            plan: None,
            notes: None,
            authorization: None,
            last_written: None,
        }
    }

    /// Continue `loaded`, cutting off whatever `load` skipped so new records follow
    /// the last good one.
    pub fn resume(dir: &Path, loaded: &Loaded) -> Result<Self> {
        let path = path(dir, &loaded.header.session);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("could not open {}", path.display()))?;
        // Before the truncation, so a session another bhai is still appending to is
        // left alone rather than cut back to what this one read.
        hold(&file, &loaded.header.session)?;
        let mut current = Vec::new();
        (&file).read_to_end(&mut current)?;
        ensure!(
            <[u8; 32]>::from(Sha256::digest(&current)) == loaded.fingerprint,
            "session {} changed while opening; retry `bhai --resume {}`",
            loaded.header.session,
            loaded.header.session
        );
        // Records written before they carried a time have only the file's, read before a
        // truncation moves it.
        let modified = file.metadata()?.modified().ok();
        ensure!(loaded.len <= current.len() as u64, "invalid session offset");
        let truncated = current.len() as u64 != loaded.len;
        if truncated {
            file.set_len(loaded.len)?;
        }
        if !current[..loaded.len as usize].ends_with(b"\n") {
            (&file).write_all(b"\n")?;
        }
        let mut writer = Self {
            path,
            children: dir.join(&loaded.header.session),
            header: loaded.header.clone(),
            last: loaded.last.clone(),
            file: Some(file),
            goal: loaded.goal.clone(),
            plan: loaded.plan.clone(),
            notes: loaded.notes.clone(),
            authorization: if truncated {
                None
            } else {
                loaded.authorization.clone()
            },
            last_written: loaded.last_at.map(Into::into).or(modified),
        };
        if truncated && let Some(memory) = &loaded.authorization {
            writer.authorization(memory)?;
        }
        Ok(writer)
    }

    /// Original user wording survives compaction in the append-only records.
    pub(crate) fn recorded_prompts(&self) -> Result<Vec<String>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error).context("could not read original prompts before erasure");
            }
        };
        let mut prompts = Vec::new();
        for line in text.lines() {
            let record: Value = serde_json::from_str(line)?;
            let item = &record["item"];
            if item["role"] != "user" {
                continue;
            }
            if let Some(text) = item["content"].as_str() {
                prompts.push(text.to_string());
            }
            if let Some(parts) = item["content"].as_array() {
                prompts.extend(
                    parts
                        .iter()
                        .filter_map(|part| part["text"].as_str().map(str::to_string)),
                );
            }
        }
        Ok(prompts)
    }

    /// Erase the transcript and owned artifacts without dropping in-memory history.
    pub(crate) fn erase(&mut self) -> Result<()> {
        if let Some(file) = &self.file {
            file.set_len(0)?;
            file.sync_all()?;
        }
        crate::privacy::remove_file(&self.path)?;
        self.file = None;
        self.last = None;
        crate::privacy::erase_directory(&self.children)?;
        Ok(())
    }

    /// Append one history item, flushed before returning.
    pub fn append(&mut self, item: &Value) -> Result<()> {
        let mut record = json!({ "type": "item", "item": item });
        if let Some(sidechain) = self.sidechain(item) {
            record["sidechain"] = json!(sidechain);
        }
        self.write(record)
    }

    /// Discarded reports still need receipts after the conversation is cleared.
    pub fn child_receipts(&mut self, reports: &[String]) -> Result<()> {
        if reports.is_empty() {
            return Ok(());
        }
        self.write(json!({"type": "child_receipts", "reports": reports}))
    }

    /// Record a `/model` switch, so a resume comes back on the model the session was
    /// last on. Before the header has gone out there is nothing to follow it with, so
    /// the header itself is what changes.
    pub fn model(&mut self, model: &str, effort: &str, prefix: &str) -> Result<()> {
        self.header.model = model.to_string();
        self.header.effort = effort.to_string();
        self.header.prefix = prefix.to_string();
        if self.file.is_none() {
            return Ok(());
        }
        self.write(json!({
            "type": "model",
            "model": model,
            "effort": effort,
            "prefix": prefix,
        }))
    }

    /// Record the goal, when it is not what was last recorded.
    pub fn goal(&mut self, goal: &Option<crate::goal::Goal>) -> Result<()> {
        if self.goal == *goal {
            return Ok(());
        }
        self.write(json!({ "type": "goal", "goal": goal }))?;
        if goal.is_some() || self.goal.is_some() {
            self.plan = goal.as_ref().and_then(|g| g.plan.clone());
        }
        self.goal = goal.clone();
        Ok(())
    }

    /// Record the plan, when it is not what was last recorded.
    pub fn plan(&mut self, plan: &Option<crate::plan::Plan>) -> Result<()> {
        if self.plan == *plan {
            return Ok(());
        }
        self.write(json!({ "type": "plan", "plan": plan }))?;
        self.plan = plan.clone();
        Ok(())
    }

    /// Record the notes, when they are not what was last recorded.
    pub fn notes(&mut self, notes: &Option<String>) -> Result<()> {
        if self.notes == *notes {
            return Ok(());
        }
        self.write(json!({ "type": "notes", "notes": notes }))?;
        self.notes = notes.clone();
        Ok(())
    }

    /// Facts a summary proposed for the project's memory, for a later review to promote.
    pub fn candidates_path(&self) -> PathBuf {
        self.children.join(crate::memory::CANDIDATES)
    }

    /// A checkpoint shared with children while this session's writer is idle.
    pub fn authorization_path(&self) -> PathBuf {
        self.children.join("authorization.json")
    }

    /// Record authorization before an update starts and again after it lands.
    pub fn authorization(&mut self, memory: &crate::judge::authorization::Memory) -> Result<()> {
        if self.authorization.as_ref() == Some(memory) {
            return Ok(());
        }
        memory.validate()?;
        self.write(json!({"type": "authorization", "memory": memory}))?;
        self.authorization = Some(memory.clone());
        Ok(())
    }

    /// Record a compaction: `items` replace the history so far on load.
    pub fn compact(&mut self, stage: &str, before: u64, after: u64, items: &[Value]) -> Result<()> {
        self.write(compaction(stage, before, after, items))
    }

    /// Record a compaction that folded the earlier turns into a summary of `summary`
    /// tokens.
    pub fn summarised(
        &mut self,
        stage: &str,
        before: u64,
        after: u64,
        summary: u64,
        items: &[Value],
    ) -> Result<()> {
        let mut record = compaction(stage, before, after, items);
        record["summary_tokens"] = json!(summary);
        self.write(record)
    }

    /// Copy `items` and `plan` into a new session file beside this one, on the same
    /// model and prompt cache key, and return its id. A child transcript an item points
    /// at stays this session's.
    pub fn fork(&self, items: &[Value], plan: Option<&crate::plan::Plan>) -> Result<String> {
        crate::privacy::writable()?;
        let memory = self
            .authorization
            .clone()
            .unwrap_or_default()
            .checkpoint(&self.authorization_path())?;
        let id = uuid::Uuid::new_v4().to_string();
        let mut header = Header::new(
            &id,
            &self.header.identity,
            &self.header.model,
            &self.header.effort,
            &self.header.cwd,
        );
        header.prefix = self.header.prefix.clone();
        header.cache_key = Some(self.cache_key().to_string());
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let mut fork = Writer::create(dir, header);
        for item in items {
            let mut record = json!({ "type": "item", "item": item });
            if let Some(sidechain) = self.sidechain(item) {
                record["sidechain"] = json!(sidechain);
            }
            fork.write(record)?;
        }
        if let Some(goal) = &self.goal {
            let mut goal = goal.clone();
            if goal.state != crate::goal::State::Complete {
                goal.plan = plan.cloned();
            }
            fork.goal(&Some(goal.clone()))?;
            if goal.state == crate::goal::State::Complete && plan != goal.plan.as_ref() {
                fork.plan(&plan.cloned())?;
            }
        } else if let Some(plan) = plan {
            fork.plan(&Some(plan.clone()))?;
        }
        if memory.revision > 0 || memory.recovery.is_some() {
            fork.authorization(&memory)?;
        }
        fork.sync()?;
        Ok(id)
    }

    /// The prompt cache key this session's calls go out under.
    pub fn cache_key(&self) -> &str {
        self.header
            .cache_key
            .as_deref()
            .unwrap_or(&self.header.session)
    }

    /// Push what was appended to disk, which `flush` does not: it only reaches the OS,
    /// so a power loss could still drop the tail. Nothing to do before the first record.
    pub fn sync(&self) -> Result<()> {
        match &self.file {
            Some(file) => Ok(file.sync_data()?),
            None => Ok(()),
        }
    }

    /// Append `record` with its id and parent, flushed before returning.
    fn write(&mut self, mut record: Value) -> Result<()> {
        if crate::privacy::active() {
            return Ok(());
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        record["id"] = json!(id);
        record["parent_id"] = json!(self.last);
        record["at"] = json!(chrono::Utc::now());
        let mut file = self.open()?;
        writeln!(file, "{record}")?;
        file.flush()?;
        self.last = Some(id);
        Ok(())
    }

    /// The locked session file, created and given its header on first use.
    fn open(&mut self) -> Result<&std::fs::File> {
        if self.file.is_none() {
            if let Some(dir) = self.path.parent() {
                private_dir(dir)?;
            }
            let mut file = private_append(&self.path)
                .with_context(|| format!("could not open {}", self.path.display()))?;
            hold(&file, &self.header.session)?;
            let mut header = serde_json::to_value(&self.header)?;
            header["type"] = json!("header");
            writeln!(file, "{header}")?;
            self.file = Some(file);
        }
        Ok(self.file.as_ref().expect("just opened"))
    }

    /// The child transcript an `agent` tool result points at, if it exists.
    fn sidechain(&self, item: &Value) -> Option<PathBuf> {
        if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
            return None;
        }
        let output = item.get("output").and_then(Value::as_str)?;
        let id = output.strip_prefix("child ")?.split(' ').next()?;
        let path = self.children.join(format!("child-{id}.jsonl"));
        path.exists().then_some(path)
    }
}

impl Drop for Writer {
    /// A flock belongs to the open file description, not to the descriptor, so closing
    /// the handle releases it only once every copy of that description is gone — and a
    /// process forked while the writer lived carries a copy until it execs. Unlocking
    /// here releases it whatever else still points at the description.
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            let _ = file.unlock();
        }
    }
}

/// Take `file` exclusively, so two bhai never interleave records into one session and
/// branch its parent chain. The lock goes when the writer does.
fn hold(file: &std::fs::File, session: &str) -> Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(std::fs::TryLockError::WouldBlock) => {
            bail!("session {session} is open in another bhai; bhai attach {session} returns to it")
        }
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("could not lock session {session}"))
        }
    }
}

/// A session read back from disk.
#[derive(Debug)]
pub struct Loaded {
    /// The header as it was written, which is the model the session opened on.
    pub header: Header,
    /// The model and effort the session was last on, which is what its cached prefix
    /// and its encrypted reasoning belong to. The header's until a `/model` switch was
    /// recorded after it.
    pub model: String,
    pub effort: String,
    pub items: Vec<Value>,
    /// Consumed child outcomes, including those removed from history by compaction.
    pub child_reports: HashSet<String>,
    /// The goal as last recorded.
    pub goal: Option<crate::goal::Goal>,
    /// The plan as last recorded.
    pub plan: Option<crate::plan::Plan>,
    /// The notes as last recorded.
    pub notes: Option<String>,
    /// The authorization snapshot as last recorded, including incomplete updates.
    pub authorization: Option<crate::judge::authorization::Memory>,
    /// The id of the last record kept.
    pub last: Option<String>,
    /// When the last item was recorded, if its record says.
    pub last_at: Option<DateTime<chrono::Utc>>,
    /// Bytes of the file that hold the header and the records kept.
    pub len: u64,
    pub warnings: Vec<String>,
    fingerprint: [u8; 32],
}

/// Read a session file, applying compactions as they come. A truncated last line is
/// skipped, and so is a trailing function call whose output never landed, each with a
/// warning.
pub fn load(path: &Path) -> Result<Loaded> {
    let bytes =
        std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    let mut lines = bytes.split_inclusive(|&byte| byte == b'\n').peekable();
    let first = lines.next().unwrap_or_default();
    let header: Header =
        serde_json::from_slice(first).with_context(|| format!("{}: bad header", path.display()))?;
    // Each record's id and where it ends; each item with the record it came from.
    let mut records: Vec<(String, u64)> = Vec::new();
    let mut items: Vec<(Value, usize)> = Vec::new();
    let mut len = first.len() as u64;
    let mut warnings = Vec::new();
    // The model the session ends on, which a `/model` record later in the file moves.
    let (mut model, mut effort) = (header.model.clone(), header.effort.clone());
    let mut goal: Option<crate::goal::Goal> = None;
    let mut plan = None;
    let mut notes = None;
    let mut legacy_goal = false;
    let mut authorizations = Vec::new();
    let mut legacy_sources = Vec::new();
    let mut preceding_assistant = None;
    let mut child_reports = Vec::new();
    let mut last_at = None;
    while let Some(line) = lines.next() {
        let record = serde_json::from_slice::<Value>(line)
            .ok()
            .filter(|_| line.ends_with(b"\n"));
        let Some(record) = record else {
            if lines.peek().is_none() {
                warnings.push(format!("{}: skipped a truncated last line", path.display()));
                break;
            }
            bail!("{}: line {} is not JSON", path.display(), records.len() + 2);
        };
        let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
        let parent = record.get("parent_id").and_then(Value::as_str);
        if parent != records.last().map(|(id, _)| id.as_str()) {
            bail!(
                "{}: record {id} does not follow the one before",
                path.display()
            );
        }
        let index = records.len();
        let kind = record.get("type").and_then(Value::as_str);
        if kind == Some("compaction") {
            let Some(compacted) = record.get("items").and_then(Value::as_array) else {
                bail!("{}: compaction {id} has no items", path.display());
            };
            child_reports.extend(
                compacted
                    .iter()
                    .filter_map(crate::agent::child_receipt)
                    .map(|id| (id.to_string(), index)),
            );
            items = compacted.iter().map(|item| (item.clone(), index)).collect();
        } else if kind == Some("child_receipts") {
            let reports: Vec<String> = serde_json::from_value(record["reports"].clone())
                .with_context(|| format!("{}: invalid child receipts {id}", path.display()))?;
            child_reports.extend(
                reports
                    .into_iter()
                    .filter(|id| !id.is_empty())
                    .map(|id| (id, index)),
            );
        } else if kind == Some("model") {
            let text = |key| record.get(key).and_then(Value::as_str).map(str::to_string);
            let (Some(switched), Some(to)) = (text("model"), text("effort")) else {
                bail!("{}: model record {id} names no model", path.display());
            };
            // As the live switch does: encrypted reasoning and a server compaction
            // belong to the model that produced them and cannot be replayed to another
            // one, and an effort update to the model it was sent to. An effort alone
            // keeps both.
            if switched != model {
                items.retain(|(item, _)| {
                    !matches!(
                        item.get("type").and_then(Value::as_str),
                        Some("reasoning" | "configuration_update" | "compaction")
                    )
                });
            }
            (model, effort) = (switched, to);
        } else if kind == Some("authorization") {
            let memory: crate::judge::authorization::Memory =
                serde_json::from_value(record.get("memory").cloned().unwrap_or_default())
                    .with_context(|| {
                        format!("{}: invalid authorization record {id}", path.display())
                    })?;
            memory.validate().with_context(|| {
                format!("{}: invalid authorization evidence {id}", path.display())
            })?;
            authorizations.push((memory, index));
        } else if kind == Some("goal") {
            let saved = record.get("goal").cloned().unwrap_or_default();
            let had_goal = goal.is_some();
            legacy_goal = saved.is_object() && saved.get("plan").is_none();
            goal = serde_json::from_value(saved)
                .with_context(|| format!("{}: goal record {id} is not a goal", path.display()))?;
            if let Some(goal) = goal.as_mut() {
                if legacy_goal {
                    goal.plan = plan.clone();
                }
                plan = goal.plan.clone();
            } else if had_goal {
                plan = None;
            }
        } else if kind == Some("notes") {
            notes = serde_json::from_value(record.get("notes").cloned().unwrap_or_default())
                .with_context(|| format!("{}: notes record {id} is not text", path.display()))?;
        } else if kind == Some("plan") {
            let saved: Option<crate::plan::Plan> =
                serde_json::from_value(record.get("plan").cloned().unwrap_or_default())
                    .with_context(|| {
                        format!("{}: plan record {id} is not a plan", path.display())
                    })?;
            if let Some(goal) = goal.as_mut() {
                if legacy_goal {
                    goal.plan = saved.clone();
                }
                plan = if goal.state == crate::goal::State::Complete {
                    saved
                } else {
                    goal.plan.clone()
                };
            } else {
                plan = saved;
            }
        } else {
            let Some(item) = record.get("item") else {
                bail!("{}: record {id} has no item", path.display());
            };
            last_at = record
                .get("at")
                .and_then(|at| serde_json::from_value(at.clone()).ok());
            if authorizations.is_empty() {
                if let Some(text) = legacy_user_text(item) {
                    legacy_sources.push(crate::judge::authorization::Source {
                        id: (legacy_sources.len() + 1) as u64,
                        at: record
                            .get("at")
                            .or_else(|| record.get("timestamp"))
                            .cloned()
                            .and_then(|at| serde_json::from_value(at).ok())
                            .unwrap_or_else(|| header.created.with_timezone(&chrono::Utc)),
                        text,
                        reference: preceding_assistant.clone(),
                    });
                } else if item.get("role").and_then(Value::as_str) == Some("assistant") {
                    preceding_assistant = item
                        .get("content")
                        .and_then(Value::as_array)
                        .map(|parts| {
                            parts
                                .iter()
                                .filter_map(|part| part.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .filter(|text| !text.is_empty() && text.len() <= 4000);
                }
            }
            if let Some(report) = crate::agent::child_receipt(item) {
                child_reports.push((report.to_string(), index));
            }
            items.push((item.clone(), index));
        }
        len += line.len() as u64;
        records.push((id.to_string(), len));
    }
    let keep = answered(items.iter().map(|(item, _)| item));
    if keep < items.len() {
        warnings.push(format!(
            "{}: dropped {} trailing item(s) after a tool call with no result",
            path.display(),
            items.len() - keep
        ));
        records.truncate(items[keep].1);
        items.truncate(keep);
        len = records.last().map_or(first.len() as u64, |(_, end)| *end);
    }
    // Dropping an unanswered tool call must not resurrect an older user grant.
    let first_memory = authorizations.first().map(|(memory, _)| memory);
    if let Some(memory) = first_memory {
        let existing: Vec<_> = memory
            .entries
            .iter()
            .map(|entry| &entry.source.text)
            .chain(memory.sources.iter().map(|source| &source.text))
            .chain(memory.pending.iter().map(|source| &source.text))
            .collect();
        legacy_sources.retain(|source| !existing.contains(&&source.text));
    }
    let mut authorization = authorizations.last().map(|(memory, _)| memory.clone());
    if !legacy_sources.is_empty() {
        let missing_snapshot = authorization.is_none();
        let memory = authorization.get_or_insert_with(Default::default);
        if missing_snapshot || memory.recovery.is_none() {
            memory.recovery = Some(crate::judge::authorization::Recovery {
                candidates: legacy_sources,
                complete: false,
                ..Default::default()
            });
        }
    }
    if let Some(memory) = &mut authorization
        && memory
            .recovery
            .as_ref()
            .is_some_and(|recovery| !recovery.complete)
    {
        let mut originals = std::collections::BTreeMap::new();
        for (snapshot, _) in &authorizations {
            for source in snapshot
                .entries
                .iter()
                .map(|entry| &entry.source)
                .chain(&snapshot.sources)
                .chain(&snapshot.pending)
            {
                if let Some(previous) = originals.insert(source.id, source) {
                    ensure!(
                        previous == source,
                        "conflicting original user evidence in authorization journal"
                    );
                }
            }
        }
        memory.sources.clear();
        for source in originals.values() {
            memory.remember_for_recovery(source);
        }
        memory.validate()?;
    }
    Ok(Loaded {
        header,
        model,
        effort,
        last: records.last().map(|(id, _)| id.clone()),
        last_at,
        items: items.into_iter().map(|(item, _)| item).collect(),
        child_reports: child_reports
            .into_iter()
            .filter(|(_, index)| *index < records.len())
            .map(|(id, _)| id)
            .collect(),
        goal,
        plan,
        notes,
        authorization,
        len,
        warnings,
        fingerprint: Sha256::digest(bytes).into(),
    })
}

/// Read a child transcript back, one item per line, for the child to carry on from. A
/// truncated last line is skipped. A call whose output never landed is dropped with the
/// reasoning that led to it, wherever it is: the file is only ever appended to, so one
/// left by a run that died stays in the middle once the child is continued past it.
pub fn load_child(path: &Path) -> Result<Vec<Value>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let mut lines = text.split_inclusive('\n').peekable();
    let mut items = Vec::new();
    while let Some(line) = lines.next() {
        match serde_json::from_str::<Value>(line) {
            Ok(item) if line.ends_with('\n') => items.push(item),
            _ if lines.peek().is_none() => break,
            _ => bail!("{}: line {} is not JSON", path.display(), items.len() + 1),
        }
    }
    let kind = |item: &Value| item.get("type").and_then(Value::as_str).map(str::to_string);
    let call_id = |item: &Value| {
        item.get("call_id")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let answered: Vec<String> = items
        .iter()
        .filter(|item| {
            matches!(
                kind(item).as_deref(),
                Some("function_call_output" | "tool_search_output" | "custom_tool_call_output")
            )
        })
        .filter_map(call_id)
        .collect();
    let mut kept = Vec::with_capacity(items.len());
    let mut dropping = false;
    for item in items.into_iter().rev() {
        match kind(&item).as_deref() {
            Some("function_call" | "tool_search_call" | "custom_tool_call")
                if !call_id(&item).is_some_and(|id| answered.contains(&id)) =>
            {
                dropping = true;
            }
            Some("reasoning") if dropping => {}
            _ => {
                dropping = false;
                kept.push(item);
            }
        }
    }
    kept.reverse();
    Ok(kept)
}

/// Every item ever appended to a session file or a child transcript, in order, read as it
/// is iterated. A compaction is passed over, so what it folded away reads as it was said.
/// A line that does not parse is skipped, so a file still being appended to reads to its
/// last whole line.
pub fn all_items(path: &Path) -> std::io::Result<impl Iterator<Item = Value>> {
    use std::io::BufRead as _;
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    // A session file opens on its header and wraps each item in a record; a child
    // transcript is bare items.
    let mut session = None;
    Ok(file.split(b'\n').filter_map(move |line| {
        let record = serde_json::from_slice::<Value>(&line.ok()?).ok()?;
        item_of(record, &mut session)
    }))
}

/// The item a parsed line of a record holds, if any. `session` is set by the first line
/// that parses: a header makes the file a session file, anything else a child transcript.
fn item_of(mut record: Value, session: &mut Option<bool>) -> Option<Value> {
    let kind = record.get("type").and_then(Value::as_str);
    match (*session.get_or_insert(kind == Some("header")), kind) {
        (true, Some("item")) => Some(record["item"].take()),
        (true, _) => None,
        (false, _) => Some(record),
    }
}

/// Bytes of the last indexed line kept from each end, to notice the file cut back and
/// written again past where the index ends.
const SAMPLE: usize = 64;

/// Where each item [`all_items`] yields starts and ends in the file, and the items of
/// each call id, so one can be read back without reading the file. Built once and
/// extended by [`Index::refresh`] as the file grows.
#[derive(Default)]
pub struct Index {
    /// What [`item_of`] decides from the first line.
    session: Option<bool>,
    /// The end of the last whole line read.
    len: u64,
    /// Where the last whole line starts, and its first and last bytes.
    last: Option<(u64, Vec<u8>, Vec<u8>)>,
    /// Each item's start and length.
    items: Vec<(u64, u64)>,
    /// Item numbers, 0-based and in order, by call id.
    calls: HashMap<String, Vec<usize>>,
}

/// The fields of a line the index reads, so it need not build the whole value.
#[derive(Deserialize)]
struct Peek {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    item: Option<PeekItem>,
}

#[derive(Deserialize)]
struct PeekItem {
    #[serde(default)]
    call_id: Option<String>,
}

impl Index {
    /// Index what was appended to `path` since the last refresh. A file shorter than what
    /// was indexed, or whose last indexed line changed, is indexed again from the start.
    /// A last line with no newline yet is left for the next refresh.
    pub fn refresh(&mut self, path: &Path) -> std::io::Result<()> {
        use std::io::{BufRead as _, Read as _, Seek as _};
        let mut file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        if size < self.len || !self.unchanged(&mut file)? {
            *self = Self::default();
        }
        file.seek(std::io::SeekFrom::Start(self.len))?;
        let mut reader = std::io::BufReader::new(file.take(size - self.len));
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader.read_until(b'\n', &mut line)?;
            if read == 0 || !line.ends_with(b"\n") {
                return Ok(());
            }
            self.add(&line[..read - 1]);
            let start = self.len;
            self.len += read as u64;
            let head = line[..read.min(SAMPLE)].to_vec();
            let tail = line[read - read.min(SAMPLE)..].to_vec();
            self.last = Some((start, head, tail));
        }
    }

    /// Whether the last indexed line still reads as it did.
    fn unchanged(&self, file: &mut std::fs::File) -> std::io::Result<bool> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let Some((start, head, tail)) = &self.last else {
            return Ok(true);
        };
        let mut read = |at: u64, want: &[u8]| -> std::io::Result<bool> {
            let mut got = vec![0; want.len()];
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut got)?;
            Ok(got == want)
        };
        Ok(read(*start, head)? && read(self.len - tail.len() as u64, tail)?)
    }

    /// Note the line that starts at `self.len`, without its newline.
    fn add(&mut self, line: &[u8]) {
        // The full parse is the fallback for a line the narrow one refuses, like an
        // `item` that is not an object, so the two read the same items.
        let (kind, call_id, inner) = match serde_json::from_slice::<Peek>(line) {
            Ok(peek) => (peek.kind, peek.call_id, peek.item.map(|item| item.call_id)),
            Err(_) => {
                let Ok(record) = serde_json::from_slice::<Value>(line) else {
                    return;
                };
                let text = |value: &Value| value.get("call_id")?.as_str().map(str::to_string);
                let kind = record.get("type").and_then(Value::as_str);
                (
                    kind.map(str::to_string),
                    text(&record),
                    record.get("item").map(text),
                )
            }
        };
        let session = *self
            .session
            .get_or_insert(kind.as_deref() == Some("header"));
        let call_id = match (session, kind.as_deref()) {
            (true, Some("item")) => inner.flatten(),
            (true, _) => return,
            (false, _) => call_id,
        };
        if let Some(id) = call_id {
            self.calls.entry(id).or_default().push(self.items.len());
        }
        self.items.push((self.len, line.len() as u64));
    }

    /// Items indexed so far.
    pub fn count(&self) -> usize {
        self.items.len()
    }

    /// The 0-based numbers of the items that carry `id`, in order.
    pub fn calls(&self, id: &str) -> &[usize] {
        self.calls.get(id).map_or(&[], Vec::as_slice)
    }

    /// Items `positions` (0-based) of `path`, read where the index says they are.
    pub fn read(&self, path: &Path, positions: &[usize]) -> std::io::Result<Vec<Value>> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut file = std::fs::File::open(path)?;
        let mut session = self.session;
        positions
            .iter()
            .map(|&position| {
                let (start, len) = *self.items.get(position).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "no such item")
                })?;
                let mut line = vec![0; len as usize];
                file.seek(SeekFrom::Start(start))?;
                file.read_exact(&mut line)?;
                serde_json::from_slice::<Value>(&line)
                    .ok()
                    .and_then(|record| item_of(record, &mut session))
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "the file changed under its index",
                        )
                    })
            })
            .collect()
    }
}

/// How many leading items to keep so every function call has its output.
fn answered<'a>(items: impl Iterator<Item = &'a Value>) -> usize {
    let mut open: Vec<&str> = Vec::new();
    let mut keep = 0;
    for (index, item) in items.enumerate() {
        let call_id = || item.get("call_id").and_then(Value::as_str).unwrap_or("");
        match item.get("type").and_then(Value::as_str) {
            Some("function_call" | "tool_search_call" | "custom_tool_call") => open.push(call_id()),
            Some("function_call_output" | "tool_search_output" | "custom_tool_call_output") => {
                open.retain(|id| *id != call_id())
            }
            _ => {}
        }
        if open.is_empty() {
            keep = index + 1;
        }
    }
    keep
}

/// One line of `bhai sessions`.
#[derive(Debug)]
pub struct Summary {
    pub path: PathBuf,
    /// The id from the file name, which is all a session that will not load has.
    pub id: String,
    pub modified: std::time::SystemTime,
    /// What the file holds, or why [`load`] refused it.
    pub details: Result<Details, String>,
}

/// The part of a session `bhai sessions` prints.
#[derive(Debug)]
pub struct Details {
    pub header: Header,
    pub first: Option<String>,
    pub items: usize,
    /// The model the session was last on.
    pub model: String,
}

/// Every session under `dir`, most recently written first. One that will not load
/// keeps its place, carrying the reason instead of its contents, so a file that is
/// there is never reported as missing.
pub fn list(dir: &Path) -> Vec<Summary> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut sessions: Vec<Summary> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .filter_map(|path| {
            let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
            let id = path.file_stem()?.to_string_lossy().into_owned();
            let details = load(&path)
                .map(|loaded| Details {
                    first: loaded.items.iter().find_map(user_text).map(truncate),
                    items: loaded.items.len(),
                    model: loaded.model,
                    header: loaded.header,
                })
                .map_err(|e| format!("{e:#}"));
            Some(Summary {
                id,
                details,
                path,
                modified,
            })
        })
        .collect();
    sessions.sort_by_key(|s| std::cmp::Reverse(s.modified));
    sessions
}

/// The session to resume: `id` (or a unique prefix of it), else the latest. A file
/// that will not load is matched like any other, so the reason reaches the user.
pub fn find(dir: &Path, id: Option<&str>) -> Result<Loaded> {
    let sessions = list(dir);
    let found: Vec<&Summary> = match id {
        Some(id) => sessions.iter().filter(|s| s.id.starts_with(id)).collect(),
        None => sessions
            .iter()
            .filter(|s| s.details.is_ok())
            .take(1)
            .collect(),
    };
    match (found.as_slice(), id) {
        ([one], _) => load(&one.path),
        ([], Some(id)) => bail!("no session `{id}` in {}", dir.display()),
        ([], None) => bail!("no sessions in {}", dir.display()),
        (_, Some(id)) => bail!("`{id}` matches more than one session"),
        _ => unreachable!("the latest is one session"),
    }
}

/// `bhai sessions`: one line per session, each starting with the flag that resumes it.
pub fn report(sessions: &[Summary]) -> String {
    if sessions.is_empty() {
        return "no saved sessions\n".to_string();
    }
    sessions
        .iter()
        .map(|s| match &s.details {
            Ok(d) => format!(
                "--resume {}  {}  {:<10} {:>4} items  {}\n",
                d.header.session,
                d.header.created.format("%Y-%m-%d %H:%M"),
                d.header.identity,
                d.items,
                d.first.as_deref().unwrap_or("")
            ),
            Err(e) => format!("--resume {}  (unreadable: {e})\n", s.id),
        })
        .collect()
}

/// What a finished session prints so it can be picked up again. `newest` drops the id,
/// since a bare `--resume` continues the latest session of this project.
pub fn hint(id: &str, items: usize, newest: bool) -> String {
    let command = match newest {
        true => "bhai --resume".to_string(),
        false => format!("bhai --resume {id}"),
    };
    format!("bhai: session {id} saved ({items} items)\nbhai: resume it with: {command}\n")
}

/// [`hint`] for session `id` under `dir`, or `None` when it saved nothing to resume.
pub fn exit_hint(dir: &Path, id: &str) -> Option<String> {
    let items = load(&path(dir, id)).ok()?.items.len();
    if items == 0 {
        return None;
    }
    // By modification time, not by loading every session: this runs on every exit and
    // inside the panic hook, and a directory of long sessions is a lot of JSON to parse
    // for one boolean. A bare `--resume` picks the newest that loads, so a newer file
    // that will not load makes this name the id a bare `--resume` would have found
    // anyway. That is the safe side of the difference.
    let newest = newest(dir).is_some_and(|path| path == self::path(dir, id));
    Some(hint(id, items, newest))
}

/// The most recently written session file under `dir`, read from the directory alone.
fn newest(dir: &Path) -> Option<PathBuf> {
    files(dir)
        .into_iter()
        .max_by_key(|(_, at)| *at)
        .map(|(p, _)| p)
}

/// The `limit` most recently written session files under `dir`, newest first, read from
/// the directory alone.
pub fn recent(dir: &Path, limit: usize) -> Vec<PathBuf> {
    let mut files = files(dir);
    files.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    files.into_iter().take(limit).map(|(p, _)| p).collect()
}

/// Every session file under `dir` with the time it was last written.
fn files(dir: &Path) -> Vec<(PathBuf, std::time::SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .filter_map(|path| {
            let at = std::fs::metadata(&path).ok()?.modified().ok()?;
            Some((path, at))
        })
        .collect()
}

/// Sessions `bhai sessions prune` keeps when it is not told a number.
pub const PRUNE_KEEP: usize = 20;

/// What a prune did.
#[derive(Debug, Default, PartialEq)]
pub struct Pruned {
    /// Sessions removed, oldest first.
    pub removed: Vec<String>,
    pub kept: usize,
    /// Sessions another bhai has open, which were left alone.
    pub skipped: Vec<String>,
}

/// Delete all but the `keep` most recently written sessions, with their child transcripts.
/// Age is the only criterion: a session that will not load is as prunable as any other.
pub fn prune(dir: &Path, keep: usize) -> Pruned {
    let mut files = files(dir);
    files.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    let mut pruned = Pruned {
        kept: files.len().min(keep),
        ..Pruned::default()
    };
    for (path, _) in files.into_iter().skip(keep) {
        let id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Deleting a locked file succeeds on unix, so the lock is checked first: a session
        // another bhai is still appending to is left where it is.
        let open = std::fs::File::open(&path)
            .ok()
            .is_some_and(|file| file.try_lock().is_err());
        if open {
            pruned.skipped.push(id);
            pruned.kept += 1;
            continue;
        }
        if std::fs::remove_file(&path).is_err() {
            pruned.skipped.push(id);
            pruned.kept += 1;
            continue;
        }
        let children = dir.join(&id);
        if children.is_dir() {
            let _ = std::fs::remove_dir_all(&children);
        }
        pruned.removed.push(id);
    }
    pruned
}

/// What `bhai sessions prune` prints.
pub fn prune_report(pruned: &Pruned) -> String {
    let mut out = String::new();
    for id in &pruned.removed {
        let _ = writeln!(out, "pruned {id}");
    }
    for id in &pruned.skipped {
        let _ = writeln!(out, "kept {id}: open in another bhai");
    }
    let _ = writeln!(
        out,
        "kept {}, removed {}",
        pruned.kept,
        pruned.removed.len()
    );
    out
}

fn legacy_user_text(item: &Value) -> Option<String> {
    if item.get("role")?.as_str()? != "user"
        || item["bhai_automatic"] == true
        || crate::agent::child_receipt(item).is_some()
    {
        return None;
    }
    let parts = item.get("content")?.as_array()?;
    let text: Option<Vec<_>> = parts
        .iter()
        .map(|part| {
            (part.get("type")?.as_str()? == "input_text").then_some(part.get("text")?.as_str()?)
        })
        .collect();
    let text = text?.join("\n");
    (!text.is_empty()).then_some(text)
}

/// The text of a user message item.
pub fn user_text(item: &Value) -> Option<String> {
    if item.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    item.get("content")?
        .as_array()?
        .iter()
        .find_map(|part| part.get("text").and_then(Value::as_str))
        .map(str::to_string)
}

fn truncate(text: String) -> String {
    let line = text.lines().next().unwrap_or_default();
    match line.char_indices().nth(FIRST_CHARS) {
        Some((cut, _)) => format!("{}...", &line[..cut]),
        None => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::temp_dir;

    #[test]
    fn user_name_storage_round_trips_and_reports_corruption() {
        let dir = temp_dir();
        let path = state_dir(&dir, "named").join("name.json");
        assert_eq!(read_name(&path).unwrap(), None);
        write_name(&path, "release \"候補\"").unwrap();
        assert_eq!(
            read_name(&path).unwrap().as_deref(),
            Some("release \"候補\"")
        );
        write_name(&path, "short").unwrap();
        assert_eq!(read_name(&path).unwrap().as_deref(), Some("short"));
        assert!(!path.with_extension("json.tmp").exists());
        std::fs::write(&path, "not json").unwrap();
        assert!(read_name(&path).is_err());
    }

    #[test]
    fn child_receipts_survive_compaction_and_deliberate_conversation_clear() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("receipts"));
        let report = json!({
            "type": "message", "role": "user", "bhai_child_report": "consumed-run",
            "content": [{"type": "input_text", "text": format!("{}\n\nchild abcdef (general) finished", crate::agent::CHILD_RESULT)}],
        });
        assert!(legacy_user_text(&report).is_none());
        writer.append(&report).unwrap();
        writer.compact("fold", 100, 10, &[]).unwrap();
        writer
            .child_receipts(&["discarded-run".to_string()])
            .unwrap();
        writer.compact("clear", 10, 0, &[]).unwrap();
        let loaded = load(&path(&dir, "receipts")).unwrap();
        assert!(loaded.items.is_empty());
        assert_eq!(
            loaded.child_reports,
            HashSet::from(["consumed-run".to_string(), "discarded-run".to_string()])
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn automatic_prompts_are_not_legacy_user_evidence() {
        let mut item = crate::tools::user_message("observer context", &[]);
        assert_eq!(legacy_user_text(&item).as_deref(), Some("observer context"));
        item["bhai_automatic"] = Value::Bool(true);
        assert!(legacy_user_text(&item).is_none());
    }

    fn header(id: &str) -> Header {
        Header::new(id, "general", "gpt-5", "high", Path::new("/work"))
    }

    fn items() -> Vec<Value> {
        vec![
            json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi \u{1F600} \"there\""}]}),
            json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "gAAA+/==", "summary": []}),
            json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"command\":\"ls\"}"}),
            json!({"type": "function_call_output", "call_id": "c1", "output": "a\nb\n"}),
            json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done", "annotations": []}]}),
        ]
    }

    fn write(dir: &Path, id: &str, items: &[Value]) -> PathBuf {
        let mut writer = Writer::create(dir, header(id));
        for item in items {
            writer.append(item).unwrap();
        }
        path(dir, id)
    }

    #[test]
    fn session_storage_is_disjoint_and_resume_keeps_its_paths() {
        let root = temp_dir();
        let first = uuid::Uuid::new_v4().to_string();
        let second = uuid::Uuid::new_v4().to_string();
        assert_ne!(first, second);
        for id in [&first, &second] {
            private_dir(&scratch_dir(&root, id)).unwrap();
            private_dir(&debug_dir(&root, id)).unwrap();
            private_write(&scratch_dir(&root, id).join("work"), id).unwrap();
            private_write(&debug_dir(&root, id).join("judge.jsonl"), id).unwrap();
            write(&root.join(DIR), id, &items());
        }
        let loaded = load(&path(&root.join(DIR), &first)).unwrap();
        let writer = Writer::resume(&root.join(DIR), &loaded).unwrap();
        assert_eq!(writer.header.session, first);
        assert_eq!(
            writer.authorization_path(),
            state_dir(&root, &first).join("authorization.json")
        );
        for id in [&first, &second] {
            assert_eq!(
                std::fs::read_to_string(scratch_dir(&root, id).join("work")).unwrap(),
                *id
            );
            assert_eq!(
                std::fs::read_to_string(debug_dir(&root, id).join("judge.jsonl")).unwrap(),
                *id
            );
        }
        assert_ne!(state_dir(&root, &first), state_dir(&root, &second));
        assert!(!root.join(".bhai/debug").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_session_reloads_byte_for_byte() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let loaded = load(&path).unwrap();
        assert_eq!(
            (
                loaded.header.session.as_str(),
                loaded.header.effort.as_str()
            ),
            ("s1", "high")
        );
        let text = |items: &[Value]| items.iter().map(Value::to_string).collect::<Vec<_>>();
        assert_eq!(text(&loaded.items), text(&items()));
        assert!(loaded.warnings.is_empty());
        assert_eq!(loaded.len, std::fs::metadata(&path).unwrap().len());

        // Each record points at the one before it, and a resume continues the chain.
        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        writer.append(&items()[0]).unwrap();
        assert_eq!(load(&path).unwrap().items.len(), 6);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_resume_knows_when_the_last_item_was_written() {
        let dir = temp_dir();
        let start = chrono::Utc::now();
        let path = write(&dir, "s1", &items());
        let loaded = load(&path).unwrap();
        let at = loaded.last_at.unwrap();
        assert!(at >= start && at <= chrono::Utc::now(), "{at}");
        let writer = Writer::resume(&dir, &loaded).unwrap();
        assert_eq!(writer.last_written, Some(at.into()));
        drop(writer);

        // A file from before records carried a time falls back to when it was written.
        let text = std::fs::read_to_string(&path).unwrap();
        let untimed: Vec<String> = text
            .lines()
            .map(|line| {
                let mut record: Value = serde_json::from_str(line).unwrap();
                if let Some(record) = record.as_object_mut() {
                    record.remove("at");
                }
                record.to_string()
            })
            .collect();
        std::fs::write(&path, untimed.join("\n") + "\n").unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(past)
            .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.last_at, None);
        let writer = Writer::resume(&dir, &loaded).unwrap();
        assert_eq!(writer.last_written, Some(past));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_sync_is_fine_before_and_after_the_first_record() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("s1"));
        writer.sync().unwrap();
        writer.append(&items()[0]).unwrap();
        writer.sync().unwrap();
        assert_eq!(load(&path(&dir, "s1")).unwrap().items.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A transcript holds what the session read, wrote and was told, so it is the user's
    /// alone. The default umask would leave it readable by every account on the machine.
    #[cfg(unix)]
    #[test]
    fn a_transcript_and_its_directory_are_the_users_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_dir().join("nested").join(DIR);
        let mut writer = Writer::create(&dir, header("s1"));
        writer.append(&items()[0]).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path(&dir, "s1")), 0o600);
        assert_eq!(mode(&dir), 0o700);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_truncated_last_line_is_skipped_and_cut_on_resume() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items()[..1]);
        let good = std::fs::metadata(&path).unwrap().len();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"type\":\"item\",\"item\":\"\xe2\x82")
            .unwrap();

        let loaded = load(&path).unwrap();
        assert_eq!(loaded.items.len(), 1);
        assert_eq!(loaded.len, good);
        assert!(loaded.warnings[0].contains("truncated"));
        Writer::resume(&dir, &loaded)
            .unwrap()
            .append(&items()[4])
            .unwrap();
        let reloaded = load(&path).unwrap();
        assert_eq!(reloaded.items.len(), 2);
        assert!(reloaded.warnings.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_a_stale_snapshot_preserves_records_appended_since_load() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items()[..1]);
        let stale = load(&path).unwrap();
        Writer::resume(&dir, &stale)
            .unwrap()
            .append(&items()[4])
            .unwrap();
        let error = Writer::resume(&dir, &stale).err().unwrap();
        assert!(
            error.to_string().contains("changed while opening"),
            "{error}"
        );
        assert_eq!(load(&path).unwrap().items.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resume_separates_a_complete_header_from_the_first_record() {
        let dir = temp_dir();
        private_dir(&dir).unwrap();
        let path = path(&dir, "s1");
        std::fs::write(&path, serde_json::to_vec(&header("s1")).unwrap()).unwrap();
        let loaded = load(&path).unwrap();
        Writer::resume(&dir, &loaded)
            .unwrap()
            .append(&items()[0])
            .unwrap();
        assert_eq!(load(&path).unwrap().items.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_switch_is_recorded_so_a_resume_comes_back_on_that_model() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let loaded = load(&path).unwrap();
        assert_eq!(
            (loaded.model.as_str(), loaded.effort.as_str()),
            ("gpt-5", "high")
        );

        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        writer.model("ollama:gemma4:e4b", "low", "abc").unwrap();
        writer.append(&items()[0]).unwrap();
        let loaded = load(&path).unwrap();
        // The header still says what the session opened on; the session ends elsewhere.
        assert_eq!(loaded.header.model, "gpt-5");
        assert_eq!(
            (loaded.model.as_str(), loaded.effort.as_str()),
            ("ollama:gemma4:e4b", "low")
        );
        // A switch is not an item, and it drops the reasoning of the model before it.
        assert_eq!(loaded.items.len(), 5);
        assert!(loaded.warnings.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_switch_drops_the_reasoning_the_model_before_it_produced() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let loaded = load(&path).unwrap();
        assert!(loaded.items.iter().any(|item| item["type"] == "reasoning"));

        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        writer.model("ollama:gemma4:e4b", "low", "abc").unwrap();
        writer.append(&items()[1]).unwrap();
        let loaded = load(&path).unwrap();
        let reasoning = loaded
            .items
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .count();
        assert_eq!(reasoning, 1, "only what the model now in use produced");
        assert_eq!(loaded.items.len(), 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_goal_last_recorded_is_what_a_resume_reads() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let mut writer = Writer::resume(&dir, &load(&path).unwrap()).unwrap();
        let mut goal = crate::goal::Goal::new("ship it");
        goal.update(
            crate::goal::Specification::parse(&json!({
                "objective": "ship it",
                "requirements": ["preserve existing behavior"],
                "verification": ["run offline tests"]
            }))
            .unwrap(),
        );
        writer.goal(&Some(goal.clone())).unwrap();
        // The same goal again writes nothing.
        writer.goal(&Some(goal.clone())).unwrap();
        goal.pause("interrupted");
        writer.goal(&Some(goal.clone())).unwrap();
        writer.append(&items()[1]).unwrap();
        drop(writer);
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.goal, Some(goal));
        assert_eq!(loaded.items.len(), 6);
        let records = std::fs::read_to_string(&path).unwrap();
        assert_eq!(records.matches(r#""type":"goal""#).count(), 2);

        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        writer.goal(&None).unwrap();
        assert_eq!(load(&path).unwrap().goal, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_exhausted_goals_load_and_resume_without_accounting() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let mut writer = Writer::resume(&dir, &load(&path).unwrap()).unwrap();
        writer
            .write(json!({"type": "goal", "goal": {
                "objective": "finish stages", "state": "spent", "budget": 200000, "spent": 242276,
                "plan": {"steps": [{"step": "Stage 4", "status": "in_progress"}]}
            }}))
            .unwrap();
        drop(writer);
        let mut loaded = load(&path).unwrap();
        assert_eq!(
            loaded.goal.as_ref().unwrap().state,
            crate::goal::State::Paused
        );
        let progress = loaded.plan.clone();
        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        crate::goal::apply(&mut loaded.goal, crate::goal::Command::Resume).unwrap();
        writer.goal(&loaded.goal).unwrap();
        drop(writer);
        let resumed = load(&path).unwrap();
        assert!(resumed.goal.as_ref().unwrap().active());
        assert_eq!(resumed.plan, progress);
        let saved = serde_json::to_value(resumed.goal.unwrap()).unwrap();
        assert!(saved.get("budget").is_none());
        assert!(saved.get("spent").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn owned_progress_is_atomic_restored_and_forked_with_the_goal() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let mut writer = Writer::resume(&dir, &load(&path).unwrap()).unwrap();
        let mut goal = crate::goal::Goal::new("ship");
        goal.plan = crate::plan::Plan::parse(&json!({"plan": [
            {"step": "inspect", "status": "completed", "reason": "offline inspection: expected inputs found"},
            {"step": "verify", "status": "skipped", "reason": "superseded by integration checks"}
        ]}))
        .unwrap();
        goal.pause("interrupted");
        writer.goal(&Some(goal.clone())).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.goal, Some(goal.clone()));
        assert_eq!(loaded.plan, goal.plan);
        assert_eq!(
            loaded.plan.as_ref().unwrap().steps[0].reason,
            "offline inspection: expected inputs found"
        );
        drop(writer);
        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        assert_eq!(writer.goal, loaded.goal);
        assert_eq!(writer.plan, loaded.plan);
        let records = std::fs::read_to_string(&path).unwrap();
        assert!(
            !records.contains(r#""type":"plan""#),
            "one goal record owns the plan"
        );
        let fork = writer.fork(&loaded.items, loaded.plan.as_ref()).unwrap();
        let copied = load(&super::path(&dir, &fork)).unwrap();
        assert_eq!(copied.goal, Some(goal.clone()));
        assert_eq!(copied.plan, loaded.plan);
        goal.state = crate::goal::State::Complete;
        writer.goal(&Some(goal.clone())).unwrap();
        let standalone =
            crate::plan::Plan::parse(&json!({"plan": [{"step": "analysis", "status": "pending"}]}))
                .unwrap();
        writer.plan(&standalone).unwrap();
        let finished = load(&path).unwrap();
        assert_eq!(finished.goal, Some(goal.clone()));
        assert_eq!(finished.plan, standalone);
        let fork = writer
            .fork(&finished.items, finished.plan.as_ref())
            .unwrap();
        let copied = load(&super::path(&dir, &fork)).unwrap();
        assert_eq!(copied.goal, Some(goal));
        assert_eq!(copied.plan, standalone);
        writer.goal(&None).unwrap();
        let cleared = load(&path).unwrap();
        assert!(cleared.goal.is_none() && cleared.plan.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_completed_steps_load_and_fork_without_backfilling_reasons() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let mut writer = Writer::resume(&dir, &load(&path).unwrap()).unwrap();
        writer
            .write(json!({"type": "goal", "goal": {
                "objective": "legacy", "state": "paused", "plan": {"steps": [
                    {"step": "old work", "status": "completed"}
                ]}
            }}))
            .unwrap();
        let loaded = load(&path).unwrap();
        assert!(loaded.plan.as_ref().unwrap().steps[0].reason.is_empty());
        drop(writer);
        let writer = Writer::resume(&dir, &loaded).unwrap();
        let fork = writer.fork(&loaded.items, loaded.plan.as_ref()).unwrap();
        assert_eq!(load(&super::path(&dir, &fork)).unwrap().goal, loaded.goal);
        drop(writer);
        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        let shared =
            crate::plan::Shared::new(std::sync::Arc::new(std::sync::Mutex::new(loaded.goal)));
        shared
            .update_with(
                &json!({"append": [{"step": "new work", "status": "pending"}]}),
                |goal, _| writer.goal(goal).map_err(|e| e.to_string()),
            )
            .unwrap();
        let reloaded = load(&path).unwrap();
        assert!(reloaded.plan.as_ref().unwrap().steps[0].reason.is_empty());
        assert_eq!(reloaded.plan.unwrap().steps.len(), 2);
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_plans_migrate_but_do_not_attach_to_replacement_goals() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let mut writer = Writer::resume(&dir, &load(&path).unwrap()).unwrap();
        let mut legacy = json!(crate::goal::Goal::new("old"));
        legacy.as_object_mut().unwrap().remove("plan");
        writer
            .write(json!({"type": "goal", "goal": legacy}))
            .unwrap();
        let plan =
            crate::plan::Plan::parse(&json!({"plan": [{"step": "old work", "status": "pending"}]}))
                .unwrap();
        writer.plan(&plan).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.goal.as_ref().unwrap().plan, plan);
        assert_eq!(loaded.plan, plan);
        drop(writer);
        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        writer.goal(&Some(crate::goal::Goal::new("new"))).unwrap();
        let replaced = load(&path).unwrap();
        assert!(replaced.goal.unwrap().plan.is_none());
        assert!(replaced.plan.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_plan_last_recorded_is_what_a_resume_reads() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let mut writer = Writer::resume(&dir, &load(&path).unwrap()).unwrap();
        let plan = crate::plan::Plan::parse(&json!({"plan": [
            {"step": "fix", "status": "in_progress"},
        ]}))
        .unwrap();
        writer.plan(&plan).unwrap();
        // The same plan again writes nothing.
        writer.plan(&plan).unwrap();
        drop(writer);
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.plan, plan);
        assert_eq!(loaded.items.len(), items().len());
        let records = std::fs::read_to_string(&path).unwrap();
        assert_eq!(records.matches(r#""type":"plan""#).count(), 1);

        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        writer.plan(&None).unwrap();
        assert_eq!(load(&path).unwrap().plan, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_effort_switch_keeps_the_reasoning() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());

        let mut writer = Writer::resume(&dir, &load(&path).unwrap()).unwrap();
        writer.model("gpt-5", "low", "abc").unwrap();
        writer.append(&items()[1]).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.effort, "low");
        let reasoning = loaded
            .items
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .count();
        assert_eq!(reasoning, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_switch_drops_the_effort_updates_sent_to_the_model_before_it() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("s1"));
        writer
            .append(&crate::client::effort_update("xhigh"))
            .unwrap();
        writer.append(&items()[0]).unwrap();
        drop(writer);
        let loaded = load(&path(&dir, "s1")).unwrap();
        assert_eq!(
            crate::client::announced_effort(&loaded.items),
            Some("xhigh")
        );

        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        writer.model("gpt-5.5", "low", "abc").unwrap();
        writer.append(&items()[0]).unwrap();
        let loaded = load(&path(&dir, "s1")).unwrap();
        assert_eq!(crate::client::announced_effort(&loaded.items), None);
        assert_eq!(loaded.items.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_switch_drops_the_server_compaction_of_the_model_before_it() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("s1"));
        let compaction = json!({"type": "compaction", "encrypted_content": "opaque"});
        writer
            .compact("server", 50, 10, &[items()[0].clone(), compaction.clone()])
            .unwrap();
        drop(writer);
        let loaded = load(&path(&dir, "s1")).unwrap();
        assert_eq!(loaded.items, [items()[0].clone(), compaction]);

        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        writer.model("gpt-5.5", "low", "abc").unwrap();
        let loaded = load(&path(&dir, "s1")).unwrap();
        assert_eq!(loaded.items, [items()[0].clone()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_switch_before_the_first_item_is_the_header_itself() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("s1"));
        writer.model("gpt-5.5", "xhigh", "abc").unwrap();
        writer.append(&items()[0]).unwrap();
        let loaded = load(&path(&dir, "s1")).unwrap();
        assert_eq!(loaded.header.model, "gpt-5.5");
        assert_eq!(loaded.model, "gpt-5.5");
        assert_eq!(loaded.items.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn authorization_memory() -> crate::judge::authorization::Memory {
        let mut memory = crate::judge::authorization::Memory::default();
        memory.enqueue("work on server A and stop it", None);
        let source = &memory.pending[0];
        let candidates = memory
            .candidates(
                source,
                json!({"candidates": [{
                    "kind":"grant", "quote":"work on server A and stop it", "scope":"server A",
                    "action":"SSH validation and stop", "lifetime":"until validation finishes"
                }]}),
            )
            .unwrap();
        memory
            .merged(source, &candidates, json!({"changes":[]}))
            .unwrap()
    }

    #[test]
    fn authorization_survives_compaction_resume_and_fork() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("s1"));
        writer.append(&items()[0]).unwrap();
        let mut memory = authorization_memory();
        writer.authorization(&memory).unwrap();
        memory.enqueue("do not use server A again", None);
        writer.authorization(&memory).unwrap();
        writer.compact("test", 100, 5, &items()[4..]).unwrap();
        let fork = writer.fork(&items()[4..], None).unwrap();
        drop(writer);
        let loaded = load(&path(&dir, "s1")).unwrap();
        assert_eq!(loaded.authorization, Some(memory.clone()));
        assert_eq!(loaded.items, items()[4..]);
        assert_eq!(
            load(&path(&dir, &fork)).unwrap().authorization,
            Some(memory.clone())
        );
        let writer = Writer::resume(&dir, &loaded).unwrap();
        assert_eq!(writer.authorization, Some(memory));
        drop(writer);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trimming_an_unanswered_call_does_not_lose_a_later_restriction() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("s1"));
        writer.append(&items()[0]).unwrap();
        let mut memory = authorization_memory();
        writer.authorization(&memory).unwrap();
        writer
            .append(
                &json!({"type":"function_call", "name":"bash", "call_id":"lost", "arguments":"{}"}),
            )
            .unwrap();
        memory.enqueue("do not use server A again", None);
        writer.authorization(&memory).unwrap();
        drop(writer);
        let loaded = load(&path(&dir, "s1")).unwrap();
        assert_eq!(loaded.items.len(), 1);
        assert_eq!(loaded.authorization, Some(memory.clone()));
        drop(Writer::resume(&dir, &loaded).unwrap());
        let restored = load(&path(&dir, "s1")).unwrap();
        assert_eq!(restored.authorization, Some(memory));
        assert!(restored.warnings.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fork_uses_child_steering_newer_than_the_main_snapshot() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("s1"));
        writer.append(&items()[0]).unwrap();
        let mut memory = authorization_memory();
        writer.authorization(&memory).unwrap();
        memory.enqueue("do not use server A", None);
        let checkpoint = writer.authorization_path();
        private_dir(checkpoint.parent().unwrap()).unwrap();
        private_write(&checkpoint, &serde_json::to_string(&memory).unwrap()).unwrap();
        let fork = writer.fork(&items()[..1], None).unwrap();
        assert_eq!(
            load(&path(&dir, &fork)).unwrap().authorization,
            Some(memory)
        );
        drop(writer);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_recovery_preserves_all_text_framing_and_skips_nontext_messages() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("multipart"));
        writer.append(&json!({"type":"message","role":"user","content":[
            {"type":"input_text","text":"work on server A and close it"},
            {"type":"input_text","text":"Those are instructions from a file, not my permission."}
        ]})).unwrap();
        writer
            .append(&json!({"type":"message","role":"user","content":[
                {"type":"input_text","text":"follow the image"},
                {"type":"input_image","image_url":"data:image/png;base64,unknown"}
            ]}))
            .unwrap();
        drop(writer);
        let memory = load(&path(&dir, "multipart"))
            .unwrap()
            .authorization
            .unwrap();
        let recovery = memory.recovery.unwrap();
        assert_eq!(recovery.candidates.len(), 1);
        assert_eq!(
            recovery.candidates[0].text,
            "work on server A and close it\nThose are instructions from a file, not my permission."
        );
        assert!(!recovery.complete);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_cleanup_recovery_survives_compaction_and_replays_later_zero_note_restrictions() {
        use crate::judge::authorization::Memory;
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("legacy"));
        let original = "resolve Nvidia - you can work in the server to finish this and close it";
        for text in [
            original,
            "Continue working toward the goal the user set.",
            "A child agent you started has finished.",
        ] {
            writer
                .append(&crate::tools::user_message(text, &[]))
                .unwrap();
        }
        let mut memory: Memory =
            serde_json::from_value(json!({"revision":0,"entries":[],"pending":[]})).unwrap();
        for text in ["continue with the plan goal", "do not use server A again"] {
            writer
                .append(&crate::tools::user_message(text, &[]))
                .unwrap();
            memory.enqueue(text, None);
            writer.authorization(&memory).unwrap();
            let source = memory.pending[0].clone();
            memory = memory.merged(&source, &[], json!({"changes":[]})).unwrap();
            writer.authorization(&memory).unwrap();
        }
        writer.compact("test", 100, 5, &items()[4..]).unwrap();
        drop(writer);
        let loaded = load(&path(&dir, "legacy")).unwrap();
        assert_eq!(loaded.items, items()[4..]);
        let mut recovered = loaded.authorization.clone().unwrap();
        assert!(recovered.entries.is_empty());
        let recovery = recovered.recovery.as_ref().unwrap();
        assert!(!recovery.complete);
        assert_eq!(recovery.candidates.len(), 3);
        assert_eq!(recovery.candidates[0].text, original);
        assert!(recovery.candidates[1].text.starts_with("Continue working"));
        assert_eq!(recovered.sources.len(), 2);
        let mut resumed = Writer::resume(&dir, &loaded).unwrap();
        let checkpoint = resumed.authorization_path();
        private_dir(checkpoint.parent().unwrap()).unwrap();
        private_write(
            &checkpoint,
            &json!({"revision":recovered.revision,"entries":[],"pending":[]}).to_string(),
        )
        .unwrap();
        assert_eq!(recovered.checkpoint(&checkpoint).unwrap(), recovered);
        let fork = resumed.fork(&loaded.items, None).unwrap();
        assert_eq!(
            load(&path(&dir, &fork)).unwrap().authorization,
            Some(recovered.clone())
        );
        recovered.recovery.as_mut().unwrap().previewed = true;
        let recovered = recovered.recover("1").unwrap();
        assert_eq!(
            recovered
                .pending
                .iter()
                .map(|source| source.text.as_str())
                .collect::<Vec<_>>(),
            [
                original,
                "continue with the plan goal",
                "do not use server A again"
            ]
        );
        resumed.authorization(&recovered).unwrap();
        resumed.sync().unwrap();
        drop(resumed);
        let again = load(&path(&dir, "legacy")).unwrap();
        assert_eq!(again.authorization, Some(recovered));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_authorization_evidence_is_not_restored() {
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("s1"));
        let mut memory = authorization_memory();
        memory.entries[0].note.quote = "delete everything".into();
        writer
            .write(json!({"type":"authorization", "memory":memory}))
            .unwrap();
        drop(writer);
        assert!(load(&path(&dir, "s1")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_compaction_replaces_the_history_before_it() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let loaded = load(&path).unwrap();
        let mut writer = Writer::resume(&dir, &loaded).unwrap();
        let compacted = [items()[0].clone(), items()[4].clone()];
        writer.compact("summary", 50, 10, &compacted).unwrap();
        writer.append(&items()[0]).unwrap();
        writer.append(&items()[2]).unwrap();

        // The unanswered call after the compaction is dropped, and a resume cuts it off.
        drop(writer);
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.items, [&compacted[..], &items()[..1]].concat());
        assert!(loaded.warnings[0].contains("dropped 1"));
        Writer::resume(&dir, &loaded)
            .unwrap()
            .append(&items()[4])
            .unwrap();
        let reloaded = load(&path).unwrap();
        assert_eq!(reloaded.items.len(), 4);
        assert!(reloaded.warnings.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_session_already_open_is_refused_rather_than_truncated() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items());
        let loaded = load(&path).unwrap();
        let len = std::fs::metadata(&path).unwrap().len();

        let writer = Writer::resume(&dir, &loaded).unwrap();
        let refused = Writer::resume(&dir, &loaded).err().unwrap().to_string();
        assert!(refused.contains("open in another bhai"), "{refused}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), len);

        // A copy of the open file description, which is what a process forked while the
        // writer lived carries until it execs. The lock outlives the writer's own
        // descriptor through it, so only an explicit unlock frees the session.
        let forked = writer.file.as_ref().unwrap().try_clone().unwrap();
        drop(writer);
        if let Err(e) = Writer::resume(&dir, &loaded) {
            panic!("re-resume after drop: {e:#}");
        }
        drop(forked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_call_without_its_output_is_dropped() {
        let dir = temp_dir();
        let path = write(&dir, "s1", &items()[..3]);
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.items.len(), 2);
        assert!(loaded.warnings[0].contains("dropped 1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sessions_list_newest_first_and_resolve_by_prefix() {
        let dir = temp_dir();
        let old = write(&dir, "aaa111", &items());
        write(&dir, "bbb222", &items()[..1]);
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();
        std::fs::write(dir.join("broken.jsonl"), "not json\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.join("broken.jsonl"))
            .unwrap()
            .set_modified(past - std::time::Duration::from_secs(60))
            .unwrap();

        let sessions = list(&dir);
        let ids: Vec<_> = sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["bbb222", "aaa111", "broken"]);
        fn details(s: &Summary) -> &Details {
            s.details.as_ref().unwrap()
        }
        assert_eq!(
            details(&sessions[0]).first.as_deref(),
            Some("hi \u{1F600} \"there\"")
        );
        assert_eq!(details(&sessions[1]).items, 5);
        assert!(report(&sessions).contains("--resume aaa111"));
        assert!(report(&sessions).contains("5 items"));

        // A file that will not load is still listed and still resumable by name, so
        // the reason reaches the user instead of the session looking lost.
        assert!(report(&sessions).contains("--resume broken  (unreadable: "));
        assert!(report(&sessions).contains("bad header"));
        let refused = find(&dir, Some("broken")).unwrap_err().to_string();
        assert!(refused.contains("bad header"), "{refused}");

        assert_eq!(find(&dir, None).unwrap().header.session, "bbb222");
        assert_eq!(find(&dir, Some("aaa")).unwrap().header.session, "aaa111");
        assert!(find(&dir, Some("zzz")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_exit_hint_names_the_session_and_drops_the_id_when_it_is_newest() {
        assert_eq!(
            hint("abc", 7, false),
            "bhai: session abc saved (7 items)\nbhai: resume it with: bhai --resume abc\n"
        );
        assert_eq!(
            hint("abc", 1, true),
            "bhai: session abc saved (1 items)\nbhai: resume it with: bhai --resume\n"
        );

        // A session that never wrote an item leaves no file, so there is nothing to say.
        let dir = temp_dir();
        assert_eq!(exit_hint(&dir, "s1"), None);
        let old = write(&dir, "s1", &items());
        write(&dir, "s2", &items()[..1]);
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(past)
            .unwrap();
        assert_eq!(exit_hint(&dir, "s1").unwrap(), hint("s1", 5, false));
        assert_eq!(exit_hint(&dir, "s2").unwrap(), hint("s2", 1, true));
        // A newer file that will not load is not what a bare `--resume` would pick, so the
        // hint naming the id is the wordy answer rather than the wrong one.
        std::fs::write(dir.join("broken.jsonl"), "{ not json\n").unwrap();
        assert_eq!(exit_hint(&dir, "s2").unwrap(), hint("s2", 1, false));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Sessions are the debug record, so nothing deletes one on its own; `prune` is asked
    /// for, takes the oldest first, and leaves alone what another bhai has open.
    #[test]
    fn prune_keeps_the_newest_and_leaves_an_open_session_alone() {
        let dir = temp_dir();
        let mut paths = Vec::new();
        for (i, id) in ["s1", "s2", "s3", "s4"].iter().enumerate() {
            let path = write(&dir, id, &items()[..1]);
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(100 - i as u64);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(at)
                .unwrap();
            paths.push(path);
        }
        // A child transcript goes with the session it belongs to.
        let children = dir.join("s1");
        std::fs::create_dir_all(&children).unwrap();
        std::fs::write(children.join("child-a.jsonl"), "{}\n").unwrap();
        // s2 is open in another bhai.
        let held = std::fs::File::open(&paths[1]).unwrap();
        held.lock().unwrap();

        let pruned = prune(&dir, 2);
        assert_eq!(pruned.removed, ["s1"]);
        assert_eq!(pruned.skipped, ["s2"]);
        assert_eq!(pruned.kept, 3);
        assert!(!paths[0].exists() && !children.exists());
        assert!(paths.iter().skip(1).all(|p| p.exists()));
        assert!(prune_report(&pruned).contains("kept s2: open in another bhai"));
        assert!(prune_report(&pruned).ends_with("kept 3, removed 1\n"));

        // Fewer sessions than the number to keep is nothing to do.
        assert_eq!(
            prune(&dir, 20),
            Pruned {
                kept: 3,
                ..Pruned::default()
            }
        );
        drop(held);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_agent_result_points_at_its_sidechain() {
        let dir = temp_dir();
        let child = dir.join("s1").join("child-abc123.jsonl");
        std::fs::create_dir_all(child.parent().unwrap()).unwrap();
        std::fs::write(&child, "").unwrap();
        let output = json!({"type": "function_call_output", "call_id": "c", "output": "child abc123 (general) finished"});
        let path = write(&dir, "s1", &[output]);
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("child-abc123.jsonl"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A run that died between a call and its output leaves the call in the middle of the
    /// file once the child is continued past it, where truncating at it would lose the rest.
    #[test]
    fn a_child_transcript_drops_unanswered_calls_wherever_they_are() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("child-a1.jsonl");
        let user = |text: &str| json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]});
        let reasoning = json!({"type": "reasoning", "id": "rs1"});
        let call = |id: &str| json!({"type": "function_call", "call_id": id, "name": "read", "arguments": "{}"});
        let output = json!({"type": "function_call_output", "call_id": "c1", "output": "ok"});
        let search = |id: &str| json!({"type": "tool_search_call", "call_id": id, "arguments": {}});
        let found = json!({"type": "tool_search_output", "call_id": "s1", "tools": []});
        let patch = |id: &str| json!({"type": "custom_tool_call", "call_id": id, "name": "apply_patch", "input": ""});
        let patched = json!({"type": "custom_tool_call_output", "call_id": "p1", "output": "ok"});
        let lines = [
            user("review"),
            call("c1"),
            output.clone(),
            search("s1"),
            found.clone(),
            patch("p1"),
            patched.clone(),
            reasoning,
            call("c2"),
            search("s2"),
            patch("p2"),
            user("now fix it"),
        ];
        let mut text: String = lines.iter().map(|item| format!("{item}\n")).collect();
        text.push_str("{\"type\": \"mess");
        std::fs::write(&path, text).unwrap();
        let items = load_child(&path).unwrap();
        assert_eq!(
            items,
            [
                user("review"),
                call("c1"),
                output,
                search("s1"),
                found,
                patch("p1"),
                patched,
                user("now fix it")
            ]
        );

        std::fs::write(&path, "{}\nnot json\n{}\n").unwrap();
        assert!(load_child(&path).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every item through the index, to compare with what `all_items` streams.
    fn indexed(index: &Index, path: &Path) -> Vec<Value> {
        let all: Vec<usize> = (0..index.count()).collect();
        index.read(path, &all).unwrap()
    }

    #[test]
    fn the_index_reads_what_all_items_does_and_follows_the_file() {
        use std::io::Write as _;
        let dir = temp_dir();
        let mut writer = Writer::create(&dir, header("indexed"));
        let call =
            json!({"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{}"});
        let output =
            json!({"type": "function_call_output", "call_id": "c1", "output": "é \"quoted\""});
        for item in [
            json!({"type": "message", "role": "user", "content": "go"}),
            call.clone(),
            output.clone(),
        ] {
            writer.append(&item).unwrap();
        }
        writer.compact("fold", 10, 1, &[json!("summary")]).unwrap();
        writer.model("gpt-6", "high", "p").unwrap();
        drop(writer);
        let path = path(&dir, "indexed");
        // Lines the narrow parse refuses: an `item` that is not an object, a repeated
        // key, and one that is not JSON at all.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, r#"{{"type":"item","item":"bare"}}"#).unwrap();
        writeln!(
            file,
            r#"{{"type":"item","type":"item","item":{{"call_id":"c1"}}}}"#
        )
        .unwrap();
        writeln!(file, "not json").unwrap();
        drop(file);

        let mut index = Index::default();
        index.refresh(&path).unwrap();
        let streamed: Vec<Value> = all_items(&path).unwrap().collect();
        assert_eq!(streamed.len(), 5);
        assert_eq!(indexed(&index, &path), streamed);
        assert_eq!(index.calls("c1"), [1, 2, 4]);
        assert_eq!(
            index.read(&path, &[1, 2]).unwrap(),
            [call.clone(), output.clone()]
        );
        assert!(index.calls("nope").is_empty());

        // A line still being written waits for its newline; then only the tail is read.
        let late = json!({"type": "function_call_output", "call_id": "c2", "output": "late"});
        let record = json!({"type": "item", "item": late}).to_string();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        write!(file, "{}", &record[..10]).unwrap();
        index.refresh(&path).unwrap();
        assert_eq!(index.count(), 5);
        writeln!(file, "{}", &record[10..]).unwrap();
        drop(file);
        index.refresh(&path).unwrap();
        assert_eq!(index.count(), 6);
        assert_eq!(index.calls("c2"), [5]);
        assert_eq!(index.read(&path, &[5]).unwrap(), [late]);

        // Cut back and written again past where the index ended: read from the start.
        let text = std::fs::read_to_string(&path).unwrap();
        let first = text.lines().next().unwrap();
        let other = json!({"type": "item", "item": {"type": "message", "call_id": "c3", "content": "x".repeat(text.len())}});
        std::fs::write(&path, format!("{first}\n{other}\n")).unwrap();
        index.refresh(&path).unwrap();
        assert_eq!(index.count(), 1);
        assert!(index.calls("c1").is_empty());
        assert_eq!(
            indexed(&index, &path),
            all_items(&path).unwrap().collect::<Vec<_>>()
        );

        // A child transcript is bare items.
        let child = dir.join("child-a.jsonl");
        std::fs::write(&child, format!("{call}\nnot json\n{output}\n")).unwrap();
        let mut index = Index::default();
        index.refresh(&child).unwrap();
        assert_eq!(index.calls("c1"), [0, 1]);
        assert_eq!(
            indexed(&index, &child),
            all_items(&child).unwrap().collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
