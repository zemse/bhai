//! The tools the model can call, and the registry the agent dispatches them through.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

pub mod agent;
pub mod aws_instance;
pub mod bash;
pub mod browser;
mod cdp;
pub mod compact;
pub mod edit;
pub mod fetch;
pub mod goal;
pub mod history;
pub mod image_gen;
pub mod judge_appeal;
pub mod mcp;
pub mod memory;
pub mod models;
pub mod monitor;
pub mod notes;
pub mod patch;
pub mod peers;
pub mod plan;
pub mod read;
pub mod recall;
pub mod schedule;
pub mod skill;
pub mod ssrf;
pub mod status;
pub mod stdin;
pub mod submit;
pub mod title;
pub mod view_image;
pub mod wait;
pub mod web;
pub mod write;

/// Every tool name, as identities refer to them.
pub const NAMES: [&str; 20] = [
    compact::NAME,
    aws_instance::NAME,
    bash::NAME,
    read::NAME,
    write::NAME,
    edit::NAME,
    skill::NAME,
    agent::NAME,
    models::NAME,
    history::FIND,
    history::READ,
    peers::LIST,
    peers::SEND,
    memory::NAME,
    web::NAME,
    fetch::NAME,
    schedule::NAME,
    monitor::NAME,
    status::NAME,
    judge_appeal::NAME,
];

/// Tool output past this is trimmed in the middle; the tail usually carries the error.
pub(crate) const MAX_OUTPUT: usize = 20_000;

/// An image past this many bytes is not sent: it would ride in every later request until
/// compaction took it out.
pub(crate) const MAX_IMAGE_BYTES: usize = 10 << 20;

/// An image past this many bytes is not taken in at all; under it, one too large to send
/// is scaled down first.
pub(crate) const MAX_IMAGE_INPUT: usize = 32 << 20;

/// The image types the Responses API reads.
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// An image a tool brings in, which goes to the model beside its text.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub mime: String,
    /// Standard base64.
    pub data: String,
}

impl Image {
    /// The image, or why it cannot be sent: a type the model cannot read, or too large.
    pub fn new(mime: &str, data: &str) -> Result<Self, String> {
        let mime = mime.trim().to_ascii_lowercase();
        if !IMAGE_TYPES.contains(&mime.as_str()) {
            return Err(format!("[image {mime}: not a type the model reads]"));
        }
        let data: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let bytes = data.len() / 4 * 3;
        if bytes > MAX_IMAGE_INPUT {
            return Err(format!(
                "[image {mime}: {bytes} bytes, past the {MAX_IMAGE_INPUT} bhai takes in]"
            ));
        }
        Ok(Self { mime, data })
    }

    fn url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data)
    }

    /// What stands for it where only text goes: the transcript, Ollama, a token count.
    fn placeholder(mime: &str) -> String {
        format!("[image {mime}]")
    }
}

/// `text` with a placeholder line for each image, for where only text goes.
pub fn with_images(text: &str, images: &[Image]) -> String {
    let mut out = text.to_string();
    for image in images {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&Image::placeholder(&image.mime));
    }
    out
}

/// The `function_call_output` that answers `call_id`: its output a string, or with images
/// a content array of the text and each image.
pub fn function_output(call_id: &str, text: &str, images: &[Image]) -> Value {
    let output = match images.is_empty() {
        true => Value::String(text.to_string()),
        false => parts(text, images),
    };
    serde_json::json!({
        "type": "function_call_output",
        "call_id": call_id,
        "output": output,
    })
}

/// Local wall time to the second, with an unambiguous timezone offset.
pub(crate) fn local_time() -> String {
    chrono::Local::now()
        .format("%d/%m/%Y %H:%M:%S %:z")
        .to_string()
}

/// Saved user wording stays intact; assistant outputs must replay byte-for-byte.
pub(crate) fn timestamp_message(mut item: Value) -> Value {
    if item.get("type").and_then(Value::as_str) == Some("message")
        && item.get("role").and_then(Value::as_str) == Some("user")
    {
        item["bhai_local_time"] = Value::String(local_time());
    }
    item
}

/// Backend items carry the saved time as text, not as an unsupported API field.
pub(crate) fn timed_input(input: &[Value]) -> Vec<Value> {
    input
        .iter()
        .cloned()
        .map(|mut item| {
            if let Some(item) = item.as_object_mut() {
                item.remove("bhai_automatic");
                item.remove(crate::agent::CHILD_RECEIPT);
            }
            let stamp = item
                .as_object_mut()
                .and_then(|item| item.remove("bhai_local_time"));
            if item.get("role").and_then(Value::as_str) == Some("user")
                && let Some(stamp) = stamp.and_then(|stamp| stamp.as_str().map(str::to_string))
                && let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut)
            {
                parts.push(serde_json::json!({
                    "type": "input_text", "text": format!("\n[local time: {stamp}]"),
                }));
            }
            item
        })
        .collect()
}

/// A user message of `text` and the images attached to it, after the text.
pub fn user_message(text: &str, images: &[Image]) -> Value {
    serde_json::json!({
        "type": "message",
        "role": "user",
        "content": parts(text, images),
    })
}

/// A content array: `text`, then each image.
fn parts(text: &str, images: &[Image]) -> Value {
    let mut parts = vec![serde_json::json!({"type": "input_text", "text": text})];
    parts.extend(
        images
            .iter()
            .map(|image| serde_json::json!({"type": "input_image", "image_url": image.url()})),
    );
    Value::Array(parts)
}

/// The placeholder for an `input_image` part, its type read off the data URL.
pub fn image_part(part: &Value) -> String {
    let url = part.get("image_url").and_then(Value::as_str);
    let mime = url
        .and_then(|u| u.strip_prefix("data:"))
        .and_then(|u| u.split_once(';'))
        .map_or("", |(mime, _)| mime);
    Image::placeholder(mime)
}

/// A tool output's text: the string, or a content array's text with a placeholder for
/// each image.
pub fn output_text(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let texts: Vec<String> = parts
                .iter()
                .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                    Some("input_image") => Some(image_part(part)),
                    _ => part.get("text").and_then(Value::as_str).map(str::to_string),
                })
                .filter(|text| !text.is_empty())
                .collect();
            texts.join("\n")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// How many images a tool output or a message's content carries.
pub fn output_images(output: &Value) -> usize {
    output.as_array().map_or(0, |parts| {
        parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("input_image"))
            .count()
    })
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// The Responses API tool definition: a function, or for `apply_patch` a custom tool.
    fn schema(&self) -> Value;
    fn needs_approval(&self) -> bool;
    /// Whether its calls may run alongside the others of one response: it changes
    /// nothing another call could read.
    fn parallel(&self) -> bool {
        false
    }
    /// Check the arguments and summarize the call in one line for the user.
    fn describe(&self, args: &Value) -> Result<String, String>;
    /// A unified diff of what the call would change, for the files it writes.
    fn preview(&self, _args: &Value) -> Option<String> {
        None
    }
    /// Run the call; returns the output and whether it counts as a success.
    fn execute<'a>(&'a self, args: &'a Value) -> BoxFuture<'a, (String, bool)>;
    /// Run the call while reporting output as it arrives; only `bash` and `write_stdin`
    /// stream.
    fn execute_live<'a>(
        &'a self,
        args: &'a Value,
        _live: Live<'a>,
    ) -> BoxFuture<'a, (String, bool)> {
        self.execute(args)
    }

    /// Run the call like `execute_live`, also returning the images it brought in. Only
    /// `view_image`, `image_gen` and `mcp_call` bring any.
    fn execute_images<'a>(
        &'a self,
        args: &'a Value,
        live: Live<'a>,
    ) -> BoxFuture<'a, (String, bool, Vec<Image>)> {
        Box::pin(async move {
            let (output, ok) = self.execute_live(args, live).await;
            (output, ok, Vec::new())
        })
    }
}

/// What a running call reports to and hears from the agent.
#[derive(Clone, Copy)]
pub struct Live<'a> {
    /// Takes output as it arrives, for the UI only; it never reaches history.
    pub progress: &'a (dyn Fn(String) + Send + Sync),
    /// Set when the user interrupts the turn.
    pub cancel: &'a AtomicBool,
    /// The conversation the call was made in; `None` outside a turn.
    pub conversation: Option<Conversation<'a>>,
}

/// What a tool that sends some of the conversation along is told about it.
#[derive(Clone, Copy, Default)]
pub struct Conversation<'a> {
    /// The id the backend knows the conversation by.
    pub id: &'a str,
    pub model: &'a str,
    /// The history up to the call, the call's own response not yet in it.
    pub history: &'a [Value],
    /// The instructions and tools the request that answered with the call was sent with.
    pub instructions: &'a str,
    pub tools: &'a [Value],
    /// The response the call came in, every item of it.
    pub response: &'a [Value],
    /// Results from earlier batches of the same response, not yet in history.
    pub prior_results: &'a [Value],
    /// The call's own id.
    pub call_id: &'a str,
}

pub struct Registry {
    tools: Vec<Box<dyn Tool>>,
    goal: Option<crate::goal::Shared>,
    goal_requested: Option<Arc<AtomicBool>>,
    /// The hub calls to functions `tool_search` loaded are resolved against.
    native: Option<Arc<crate::mcp::Hub>>,
    /// A child's worktree, which its calls are moved into.
    rooted: Option<crate::worktrees::Rooted>,
}

impl Registry {
    /// No tools or MCP connections. Hosts add only the tools they want to expose.
    pub fn empty() -> Self {
        Self {
            tools: Vec::new(),
            native: None,
            rooted: None,
            goal: None,
            goal_requested: None,
        }
    }

    /// Every built-in tool, including `register_skills` for startup and on-demand repo skills.
    pub fn new(skills: Vec<crate::skills::Skill>) -> Self {
        let seen = read::Seen::default();
        let mut tools: Vec<Box<dyn Tool>> = vec![
            Box::new(bash::Bash),
            Box::new(aws_instance::AwsInstance::default()),
            Box::new(read::Read { seen: seen.clone() }),
            Box::new(write::Write { seen: seen.clone() }),
            Box::new(edit::Edit { seen: seen.clone() }),
            Box::new(patch::ApplyPatch { seen }),
            Box::new(view_image::ViewImage),
            Box::new(stdin::WriteStdin),
            Box::new(fetch::Fetch::default()),
        ];
        tools.push(Box::new(skill::Skill {
            skills,
            reload: None,
        }));
        Self {
            tools,
            native: None,
            rooted: None,
            goal: None,
            goal_requested: None,
        }
    }

    /// `mcp_search` and `mcp_call`, when the hub has tools to offer, and `tool_search` when
    /// the session turned it on.
    pub fn with_mcp(mut self, hub: Option<Arc<crate::mcp::Hub>>) -> Self {
        if let Some(hub) = hub.filter(|h| h.has_tools()) {
            self.tools.push(Box::new(mcp::Search {
                hub: Arc::clone(&hub),
            }));
            if hub.tool_search() {
                self.tools.push(Box::new(mcp::ToolSearch {
                    hub: Arc::clone(&hub),
                }));
                self.native = Some(Arc::clone(&hub));
            }
            self.tools.push(Box::new(mcp::Call { hub }));
        }
        self
    }

    /// A call to a function `tool_search` loaded, as the `mcp_call` that runs it; `None`
    /// for any other call.
    pub async fn resolve(&self, call: &Value) -> Option<Value> {
        mcp::resolve(self.native.as_deref()?, call).await
    }

    /// The `agent` tool and its `close_agent`, for a parent session only.
    pub fn with_agent(mut self, agent: agent::Agent) -> Self {
        self.tools.push(Box::new(agent::Close {
            cancel: Arc::clone(&agent.cancel),
        }));
        self.tools.push(Box::new(agent));
        self
    }

    /// The `models` tool, which only a session that can delegate has a use for.
    pub fn with_models(mut self, models: models::Models) -> Self {
        self.tools.push(Box::new(models));
        self
    }

    /// `goal`, for the main agent. Added past the identity's narrowing, so every
    /// persistent objective can be completed or blocked.
    pub fn with_goal(mut self, goal: goal::Goal) -> Self {
        self.goal = Some(Arc::clone(&goal.goal));
        self.goal_requested = Some(Arc::clone(&goal.requested));
        self.tools.push(Box::new(goal));
        self
    }

    /// Queued user instructions carry the same authority as a newly opened user turn.
    pub fn user_followup(&self) {
        if let Some(requested) = &self.goal_requested {
            requested.store(true, Ordering::Relaxed);
        }
        if let Some(shared) = &self.goal
            && let Some(goal) = shared.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
        {
            goal.user_followup();
        }
    }

    /// Implementation waits for current scope and a goal-owned plan; inspection stays available.
    pub fn implementation_block(&self, name: &str, args: &Value) -> Option<&'static str> {
        let shared = self.goal.as_ref()?;
        let shared = shared.lock().unwrap_or_else(|e| e.into_inner());
        let goal = shared.as_ref()?;
        if !goal.active() {
            return None;
        }
        let reason = goal.review_required().or_else(|| {
            (goal.active() && goal.plan.as_ref().is_none_or(|p| p.steps.is_empty()))
                .then_some("Create a short outcome-oriented goal plan with update_plan before implementation. Planning and read-only inspection remain available.")
        })?;
        let implementation = match name {
            "write" | "edit" | "apply_patch" | "agent" => true,
            "bash" => !args
                .get("command")
                .and_then(Value::as_str)
                .and_then(crate::permissions::bash::parse)
                .is_some_and(|commands| {
                    commands.iter().all(|c| {
                        c.writes.is_empty() && crate::permissions::bash::is_read_only(&c.words)
                    })
                }),
            "write_stdin" => args
                .get("chars")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s != "\u{3}"),
            _ => false,
        };
        implementation.then_some(reason)
    }

    /// `update_plan`, for the main agent, past the identity's narrowing like `goal`: it
    /// touches nothing but the checklist.
    pub fn with_plan(mut self, plan: plan::UpdatePlan) -> Self {
        self.tools.push(Box::new(plan));
        self
    }

    /// `find_sessions` and `read_session` over the sessions in `dir`, for the main agent.
    /// `current` is the session itself, which a search leaves out.
    pub fn with_history(mut self, dir: std::path::PathBuf, current: String) -> Self {
        self.tools.push(Box::new(history::FindSessions {
            dir: dir.clone(),
            current,
        }));
        self.tools.push(Box::new(history::ReadSession { dir }));
        self
    }

    /// `recall` over this agent's own record. It is added past the identity's narrowing:
    /// it reads back only what the session already held.
    pub fn with_recall(mut self, recall: recall::Recall) -> Self {
        self.tools.push(Box::new(recall));
        self
    }

    /// `remember`, appending to the memory file at `path`, for the main agent. What it
    /// saves goes to `notes` too, so it applies for the rest of the session.
    pub fn with_memory(mut self, path: std::path::PathBuf, notes: crate::notes::Shared) -> Self {
        self.tools.push(Box::new(memory::Remember { path, notes }));
        self
    }

    /// `update_notes`, for the main agent, past the identity's narrowing like
    /// `update_plan`: it touches nothing outside the session.
    pub fn with_notes(mut self, notes: crate::notes::Shared) -> Self {
        self.tools.push(Box::new(notes::UpdateNotes { notes }));
        self
    }

    /// `schedule`, for the main agent of a session that fires the schedules it sets.
    pub fn with_schedule(mut self, schedule: schedule::Schedule) -> Self {
        self.tools.push(Box::new(schedule));
        self
    }

    /// `submit_result`, for a child whose step holds it to a contract. It is added past
    /// the identity's narrowing, since without it the child has no way to answer.
    pub fn with_submit(mut self, submit: submit::Submit) -> Self {
        self.tools.push(Box::new(submit));
        self
    }

    /// Append a host tool. Names must be unique within the registry.
    pub fn with_tool(mut self, tool: Box<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// The built-in tools and `register_skills`, narrowed to an identity's tools.
    pub fn for_identity(
        skills: Vec<crate::skills::Skill>,
        identity: &crate::identity::Identity,
    ) -> Self {
        let mut registry = Self::new(skills);
        registry.tools.retain(|t| identity.allows_tool(t.name()));
        registry
    }

    /// The tools a session's prompt allows: its skills, MCP tools, web search and image
    /// generation, narrowed to its identity's tools. Its identity's `mcp` globs already
    /// narrowed the MCP tools.
    pub fn for_prompt(prompt: &crate::prompt::SystemPrompt) -> Self {
        let mut registry = Self::new(prompt.skills.clone()).with_mcp(prompt.mcp.clone());
        if let Some(reload) = &prompt.reload
            && let Some(tool) = registry
                .tools
                .iter_mut()
                .find(|tool| tool.name() == skill::NAME)
        {
            *tool = Box::new(skill::Skill {
                skills: prompt.skills.clone(),
                reload: Some((reload.clone(), prompt.identity.clone())),
            });
        }
        if prompt.web_search {
            registry.tools.push(Box::new(web::WebSearch::codex()));
        }
        if prompt.image_gen {
            registry.tools.push(Box::new(image_gen::ImageGen::codex()));
        }
        registry
            .tools
            .retain(|t| prompt.identity.allows_tool(t.name()));
        registry
    }

    /// Use the permission checkout for AWS capabilities, not the process directory.
    pub fn with_aws_root(mut self, root: &Path) -> Self {
        if let Some(tool) = self
            .tools
            .iter_mut()
            .find(|tool| tool.name() == aws_instance::NAME)
        {
            *tool = Box::new(aws_instance::AwsInstance::at(root.to_path_buf()));
        }
        self
    }

    pub fn with_aws_policy(
        mut self,
        policy: Arc<crate::permissions::Policy>,
        judge: Option<Arc<crate::judge::Judge>>,
    ) -> Self {
        if let Some(judge) = &judge {
            self.tools.push(Box::new(judge_appeal::JudgeAppeal {
                judge: Arc::clone(judge),
            }));
        }
        if let Some(tool) = self
            .tools
            .iter_mut()
            .find(|tool| tool.name() == aws_instance::NAME)
        {
            let aws = aws_instance::AwsInstance::at(policy.cwd().to_path_buf());
            *tool = Box::new(match judge {
                Some(judge) => aws.with_authorization(policy, judge),
                None => aws,
            });
        }
        self
    }

    /// Move every call into a child's worktree before it is run.
    pub fn with_workdir(mut self, rooted: crate::worktrees::Rooted) -> Self {
        self.rooted = Some(rooted);
        self
    }

    /// Where automation for this registry runs, including a child's worktree.
    pub(crate) fn workdir<'a>(&'a self, fallback: &'a std::path::Path) -> &'a std::path::Path {
        self.rooted
            .as_ref()
            .map(|rooted| rooted.workdir.as_path())
            .unwrap_or(fallback)
    }

    /// `args` for a call to `name`, moved into the worktree when there is one.
    pub fn rooted(&self, name: &str, args: Value) -> Value {
        match &self.rooted {
            Some(rooted) => rooted.args(name, args),
            None => args,
        }
    }

    /// Rooted `args` as the permission rules must see them: as the same call in the
    /// checkout when there is a worktree.
    pub fn checked(&self, name: &str, args: &Value) -> Value {
        match &self.rooted {
            Some(rooted) => rooted.checked(name, args),
            None => args.clone(),
        }
    }

    /// Only the tools named in `names`. A function `tool_search` loaded runs as `mcp_call`,
    /// so calls to one resolve only while `mcp_call` is kept, whether or not
    /// `tool_search` is.
    pub fn only(mut self, names: &[String]) -> Self {
        self.tools
            .retain(|t| names.iter().any(|name| name == t.name()));
        if !self.tools.iter().any(|t| t.name() == mcp::CALL) {
            self.native = None;
        }
        self
    }

    /// Tool names in registration order.
    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    pub fn schemas(&self) -> Vec<Value> {
        self.tools.iter().map(|t| t.schema()).collect()
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        if crate::privacy::active()
            && matches!(
                name,
                "agent" | "remember" | "schedule" | "monitor" | "image_gen"
            )
        {
            return None;
        }
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|t| t.as_ref())
    }

    /// Whether `call` may run alongside the others of its response. A call to a function
    /// `tool_search` loaded is an `mcp_call`, which may change anything.
    pub fn parallel(&self, call: &Value) -> bool {
        call.get("type").and_then(Value::as_str) == Some("function_call")
            && call
                .get("name")
                .and_then(Value::as_str)
                .and_then(|name| self.get(name))
                .is_some_and(|tool| tool.parallel())
    }

    /// The output for a call to a tool that does not exist.
    pub fn unknown(&self, name: &str) -> String {
        let names: Vec<_> = self
            .tools
            .iter()
            .map(|t| format!("`{}`", t.name()))
            .collect();
        format!(
            "Unknown tool `{name}`. Available tools: {}.",
            names.join(", ")
        )
    }
}

/// A `custom_tool_call` as the `function_call` it is run as, its freeform input carried
/// as the one argument `input`.
pub fn custom_call(item: &Value) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some("custom_tool_call") {
        return None;
    }
    let input = item
        .get("input")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(serde_json::json!({
        "type": "function_call",
        "name": item.get("name").cloned().unwrap_or(Value::Null),
        "call_id": item.get("call_id").cloned().unwrap_or(Value::Null),
        "arguments": serde_json::json!({ "input": input }).to_string(),
    }))
}

/// The `custom_tool_call_output` that answers `call_id`.
pub fn custom_output(call_id: &str, output: &str) -> Value {
    serde_json::json!({
        "type": "custom_tool_call_output",
        "call_id": call_id,
        "output": output,
    })
}

/// Parse a `function_call`'s JSON-string arguments into an object.
pub fn parse_arguments(arguments: &str) -> Result<Value, String> {
    let parsed: Value = serde_json::from_str(arguments)
        .map_err(|e| format!("arguments were not valid JSON: {e}. Send a JSON object."))?;
    if parsed.is_object() {
        Ok(parsed)
    } else {
        Err("arguments must be a JSON object.".to_string())
    }
}

fn string_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// The required absolute path argument `path`.
fn path_arg(args: &Value) -> Result<&Path, String> {
    let path = string_arg(args, "path")
        .filter(|p| !p.is_empty())
        .ok_or_else(|| "missing required string field `path`.".to_string())?;
    if !Path::new(path).is_absolute() {
        return Err(format!(
            "`path` must be absolute, got `{path}`. Prefix it with the working directory."
        ));
    }
    Ok(Path::new(path))
}

/// A file read for an approval preview is skipped past this.
const MAX_PREVIEW_BYTES: u64 = 1 << 20;

/// The text a write or edit preview diffs against. It runs before the user is asked, so
/// anything but a small regular file is an error: a fifo blocks and `/dev/zero` never ends.
pub(crate) fn preview_text(path: &Path) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind, Read};
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_PREVIEW_BYTES {
        return Err(Error::from(ErrorKind::InvalidInput));
    }
    let mut bytes = Vec::new();
    // Bounded again in case the file grew since the check.
    std::fs::File::open(path)?
        .take(MAX_PREVIEW_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PREVIEW_BYTES {
        return Err(Error::from(ErrorKind::InvalidInput));
    }
    String::from_utf8(bytes).map_err(|_| Error::from(ErrorKind::InvalidData))
}

pub fn truncate(s: &str) -> String {
    if s.len() <= MAX_OUTPUT {
        return s.to_string();
    }
    let head = floor_boundary(s, MAX_OUTPUT / 2);
    let tail = ceil_boundary(s, s.len() - MAX_OUTPUT / 2);
    format!(
        "{}\n\n[... {} bytes trimmed ...]\n\n{}",
        &s[..head],
        tail - head,
        &s[tail..]
    )
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Run before `main`, while the process has one thread. A bhai `bash` sets `TMPDIR` to
/// the session's scratch, which the guards protect and the project's repository holds,
/// and tests build their trees under the temp dir expecting neither.
#[cfg(test)]
#[used]
#[allow(unsafe_code)]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
static TEST_TEMP_ROOT: extern "C" fn() = {
    extern "C" fn outside_any_project() {
        let dir = std::env::temp_dir();
        if crate::permissions::rules::is_protected(&dir, None)
            || dir.ancestors().any(|d| d.join(".git").exists())
        {
            // SAFETY: no other thread exists yet to read the environment.
            unsafe { std::env::set_var("TMPDIR", "/tmp") }
        }
    }
    outside_any_project
};

/// A fresh empty directory for a test.
#[cfg(test)]
pub fn temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("bhai-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_followups_gate_implementation_until_spec_and_plan_are_reconciled() {
        let mut saved = crate::goal::Goal::new("follow-ups");
        saved.plan = crate::plan::Plan::parse(&json!({"plan": [
            {"step": "example", "status": "pending"}
        ]}))
        .unwrap();
        let shared = Arc::new(std::sync::Mutex::new(Some(saved)));
        let requested = Arc::new(AtomicBool::new(false));
        let plan = crate::plan::Shared::new(Arc::clone(&shared));
        let registry = Registry::empty().with_goal(goal::Goal {
            children: Arc::default(),
            goal: Arc::clone(&shared),
            plan: plan.clone(),
            requested: Arc::clone(&requested),
        });
        assert!(registry.implementation_block("write", &json!({})).is_none());
        registry.user_followup();
        assert!(requested.load(Ordering::Relaxed));
        assert!(
            registry
                .implementation_block("write", &json!({}))
                .unwrap()
                .contains("goal update")
        );
        for name in ["read", "goal", "update_plan", "status"] {
            assert!(registry.implementation_block(name, &json!({})).is_none());
        }
        shared
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .update(crate::goal::Specification {
                objective: "follow-ups".into(),
                requirements: vec!["Defer hook tests".into()],
                verification: vec!["Compile example".into()],
            });
        assert!(
            registry
                .implementation_block("edit", &json!({}))
                .unwrap()
                .contains("update_plan")
        );
        assert!(
            plan.update_with(&json!({"changes": []}), |_, _| Err("disk full".into()))
                .is_err()
        );
        assert!(registry.implementation_block("edit", &json!({})).is_some());
        plan.update(&json!({"changes": []})).unwrap();
        assert!(registry.implementation_block("edit", &json!({})).is_none());
        shared
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .pause("interrupted");
        for state in [crate::goal::State::Paused, crate::goal::State::Blocked] {
            shared.lock().unwrap().as_mut().unwrap().state = state;
            registry.user_followup();
            for (name, args) in [
                ("bash", json!({"command": "chrome-debug"})),
                ("write", json!({})),
                ("agent", json!({})),
            ] {
                assert!(registry.implementation_block(name, &args).is_none());
            }
            assert_eq!(shared.lock().unwrap().as_ref().unwrap().state, state);
        }
    }

    #[test]
    fn setting_aws_scope_preserves_registration_order_and_identity_narrowing() {
        let registry = Registry::new(vec![]);
        let scoped = Registry::new(vec![]).with_aws_root(Path::new("/policy-checkout"));
        assert_eq!(registry.names(), scoped.names());
        assert!(
            Registry::empty()
                .with_aws_root(Path::new("/policy-checkout"))
                .names()
                .is_empty()
        );
    }

    #[test]
    fn timestamps_use_local_date_time_seconds_and_offset() {
        let before = chrono::Local::now();
        let stamp = local_time();
        let parsed = chrono::DateTime::parse_from_str(&stamp, "%d/%m/%Y %H:%M:%S %:z").unwrap();
        let after = chrono::Local::now();
        assert_eq!(stamp.len(), 26);
        assert!(parsed.timestamp() >= before.timestamp());
        assert!(parsed.timestamp() <= after.timestamp());
        assert_eq!(parsed.offset(), before.offset());
    }

    #[test]
    fn message_timestamps_preserve_wording_and_non_message_items() {
        let user = timestamp_message(user_message("original wording", &[]));
        assert_eq!(user["content"][0]["text"], "original wording");
        assert_eq!(crate::tokens::item_text(&user).unwrap(), "original wording");
        let input = timed_input(std::slice::from_ref(&user));
        assert!(input[0].get("bhai_local_time").is_none());
        assert_eq!(input[0]["content"][1]["type"], "input_text");
        assert_eq!(
            input[0]["content"][1]["text"],
            format!(
                "\n[local time: {}]",
                user["bhai_local_time"].as_str().unwrap()
            )
        );
        assert_eq!(timed_input(std::slice::from_ref(&user)), input);
        let assistant = timestamp_message(json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "answer"}],
        }));
        assert_eq!(assistant["content"][0]["text"], "answer");
        assert_eq!(crate::tokens::item_text(&assistant).unwrap(), "answer");
        assert!(assistant.get("bhai_local_time").is_none());
        assert_eq!(timed_input(std::slice::from_ref(&assistant)), [assistant]);
        let call = json!({"type": "function_call", "call_id": "c", "name": "bash"});
        assert_eq!(timestamp_message(call.clone()), call);
        let reasoning = json!({"type": "reasoning", "summary": []});
        assert_eq!(timestamp_message(reasoning.clone()), reasoning);
    }

    #[test]
    fn child_delivery_receipts_never_reach_model_input() {
        let item = json!({
            "type": "message", "role": "user", "bhai_child_report": "private-receipt",
            "content": [{"type": "input_text", "text": "child result"}],
        });
        let input = timed_input(std::slice::from_ref(&item));
        assert!(input[0].get(crate::agent::CHILD_RECEIPT).is_none());
        assert_eq!(input[0]["content"], item["content"]);
        assert!(item.get(crate::agent::CHILD_RECEIPT).is_some());
    }

    #[test]
    fn schemas_serialize_with_the_expected_names() {
        let names: Vec<_> = Registry::new(Vec::new())
            .schemas()
            .iter()
            .map(|s| {
                if s["name"] != patch::NAME {
                    assert_eq!(s["type"], "function");
                    assert_eq!(s["parameters"]["type"], "object");
                }
                s["name"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(
            names,
            [
                "bash",
                "aws_instance",
                "read",
                "write",
                "edit",
                "apply_patch",
                "view_image",
                "write_stdin",
                "fetch",
                "register_skills"
            ]
        );
    }

    #[test]
    fn only_read_view_image_skill_and_write_stdin_skip_approval() {
        let skill = crate::skills::Skill {
            name: "s".to_string(),
            description: String::new(),
            dir: "/s".into(),
            source: "~/.claude/skills".to_string(),
        };
        let registry = Registry::new(vec![skill]);
        assert_eq!(registry.schemas().len(), 10);
        for name in ["bash", "write", "edit", "apply_patch", "fetch"] {
            assert!(registry.get(name).unwrap().needs_approval(), "{name}");
        }
        assert!(!registry.get("read").unwrap().needs_approval());
        assert!(!registry.get("view_image").unwrap().needs_approval());
        assert!(!registry.get("register_skills").unwrap().needs_approval());
        // The policy asks about what it types; a poll is not asked about.
        assert!(!registry.get("write_stdin").unwrap().needs_approval());
        assert!(Registry::new(Vec::new()).get("register_skills").is_some());
    }

    #[tokio::test]
    async fn loaded_functions_resolve_while_mcp_call_is_kept() {
        use crate::mcp::{Hub, ToolInfo};
        let hub = Arc::new(
            Hub::offline(vec![("gh", vec![ToolInfo::test("gh", "get_issue", "")])])
                .with_tool_search(),
        );
        let call = serde_json::json!({"type": "function_call", "call_id": "c1",
            "namespace": "mcp__gh__", "name": "get_issue", "arguments": "{}"});
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let registry = || Registry::new(Vec::new()).with_mcp(Some(Arc::clone(&hub)));
        let kept = registry().only(&names(&["read", mcp::SEARCH, mcp::CALL]));
        assert!(kept.get(mcp::TOOL_SEARCH).is_none());
        assert_eq!(kept.resolve(&call).await.unwrap()["name"], mcp::CALL);
        let dropped = registry().only(&names(&["read", mcp::TOOL_SEARCH]));
        assert!(dropped.resolve(&call).await.is_none());
    }

    #[test]
    fn image_gen_is_offered_when_the_prompt_turns_it_on_and_needs_approval() {
        let off = crate::prompt::system_prompt(&[], Vec::new());
        assert!(Registry::for_prompt(&off).get(image_gen::NAME).is_none());
        let on = crate::prompt::SystemPrompt {
            image_gen: true,
            ..crate::prompt::system_prompt(&[], Vec::new())
        };
        let registry = Registry::for_prompt(&on);
        assert!(registry.get(image_gen::NAME).unwrap().needs_approval());
        let call = serde_json::json!({"type": "function_call", "name": image_gen::NAME});
        assert!(!registry.parallel(&call));
    }

    #[test]
    fn an_unknown_tool_lists_the_available_ones() {
        let registry = Registry::new(Vec::new());
        assert!(registry.get("nope").is_none());
        let out = registry.unknown("nope");
        assert!(out.contains("`nope`"), "{out}");
        assert!(
            out.contains("`bash`, `aws_instance`, `read`, `write`, `edit`"),
            "{out}"
        );
    }

    #[test]
    fn a_custom_tool_call_runs_as_a_function_call_and_is_answered_in_kind() {
        let item = json!({"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch",
            "input": "*** Begin Patch\n*** End Patch"});
        let call = custom_call(&item).unwrap();
        assert_eq!(call["type"], "function_call");
        assert_eq!(call["name"], "apply_patch");
        assert_eq!(call["call_id"], "c1");
        let args = parse_arguments(call["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["input"], "*** Begin Patch\n*** End Patch");
        assert!(custom_call(&json!({"type": "function_call"})).is_none());
        let output = custom_output("c1", "done");
        assert_eq!(output["type"], "custom_tool_call_output");
        assert_eq!(output["call_id"], "c1");
        assert_eq!(output["output"], "done");
    }

    #[test]
    fn images_ride_in_a_content_array_and_read_back_as_placeholders() {
        let plain = function_output("c1", "ok", &[]);
        assert_eq!(plain["output"], "ok");
        assert_eq!(output_images(&plain["output"]), 0);

        let image = Image::new("Image/PNG", "iVBO\nRw0K").unwrap();
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.data, "iVBORw0K");
        let item = function_output("c1", "shot", &[image.clone(), image]);
        assert_eq!(item["type"], "function_call_output");
        assert_eq!(item["call_id"], "c1");
        let parts = item["output"].as_array().unwrap();
        assert_eq!(parts[0], json!({"type": "input_text", "text": "shot"}));
        assert_eq!(
            parts[1],
            json!({"type": "input_image", "image_url": "data:image/png;base64,iVBORw0K"})
        );
        assert_eq!(output_images(&item["output"]), 2);
        assert_eq!(
            output_text(&item["output"]),
            "shot\n[image image/png]\n[image image/png]"
        );
    }

    #[test]
    fn a_user_message_without_images_is_the_plain_text_one() {
        assert_eq!(user_message("hi", &[]), crate::compact::user_message("hi"));
        let image = Image::new("image/png", "iVBORw0K").unwrap();
        let item = user_message("see [image #1]", &[image]);
        assert_eq!(item["content"][0]["text"], "see [image #1]");
        assert_eq!(output_images(&item["content"]), 1);
        assert_eq!(image_part(&item["content"][1]), "[image image/png]");
    }

    #[test]
    fn an_image_the_model_cannot_take_is_refused_with_a_reason() {
        let svg = Image::new("image/svg+xml", "PHN2Zz4=").unwrap_err();
        assert!(svg.contains("not a type the model reads"), "{svg}");
        let huge = "A".repeat(MAX_IMAGE_INPUT / 3 * 4 + 8);
        let large = Image::new("image/png", &huge).unwrap_err();
        assert!(large.contains("past the"), "{large}");
        assert_eq!(with_images("", &[]), "");
        let image = Image::new("image/jpeg", "/9j/").unwrap();
        assert_eq!(with_images("", &[image]), "[image image/jpeg]");
    }

    #[test]
    fn arguments_must_be_a_json_object() {
        assert!(parse_arguments(r#"{"a":1}"#).is_ok());
        assert!(parse_arguments("[1]").is_err());
        assert!(parse_arguments("not json").is_err());
    }

    #[test]
    fn relative_paths_are_rejected() {
        let err = path_arg(&json!({"path": "src/main.rs"})).unwrap_err();
        assert!(err.contains("absolute"), "{err}");
        assert!(path_arg(&json!({})).is_err());
        assert!(path_arg(&json!({"path": "/tmp/x"})).is_ok());
    }

    #[test]
    fn truncate_keeps_both_ends_and_stays_valid_utf8() {
        let long = "é".repeat(MAX_OUTPUT);
        let out = truncate(&long);
        assert!(out.len() < long.len());
        assert!(out.contains("bytes trimmed"));
        assert!(out.starts_with('é') && out.ends_with('é'));
    }
}
