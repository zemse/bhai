//! UI state and the event handling that mutates it.

use ratatui::crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tui_input::InputRequest;
use tui_input::backend::crossterm::to_input_request;

use crate::askpass::{self, Secret};
use crate::background;
use crate::bgview::{Act, BgView};
use crate::branch::Branch;
use crate::client::Usage;
use crate::clipboard;
use crate::commands::{self, Item, command};
use crate::compact::Limits;
use crate::debug;
use crate::diff::DiffView;
use crate::entries::Entries;
pub use crate::entries::Entry;
use crate::input::{Attachments, Editor, History, kept_out, shell_command};
use crate::limits::{self, RateLimits};
use crate::markdown::{self};
use crate::models::{Choice, Picker};
use crate::permissions::{Answer, Mode, Remember};
use crate::profile::{self, Transcript};
use crate::search::{Kind, Pick, Search};
use crate::session::{APPROVAL_SETTLE, Approval, ChildRow, Event, Prompt, Session, SubmitError};
use crate::skills::Skill;
use crate::speed::Speed;
use crate::statusline;
use crate::workflow::{self, Found};
use crate::wrap::Join;

/// Lines a mouse wheel notch moves the transcript.
const WHEEL_LINES: usize = 3;

/// Most lines one tick of a selection drag held past the edge of the transcript moves it.
/// A row past the edge is a line, so a small overshoot creeps and a big one travels.
const EDGE_LINES: isize = 5;

/// What `/hooks` prints after the hooks in force, and alone for anything it does not take.
const HOOKS_USAGE: &str = "/hooks import copies the hooks in ~/.claude/settings.json into \
~/.config/bhai/hooks.json.
  /hooks import project   .claude/settings.json and settings.local.json into .bhai/hooks.json
bhai never reads Claude Code's hooks on its own. Project hooks run once /trust covers them.";

/// Presses on one cell this close together count as a double or triple click.
const MULTI_CLICK: Duration = Duration::from_millis(400);

/// What bare `/allow` prints. The rule syntax is the config's, and the examples are the
/// three shapes it takes rather than a grammar.
const ALLOW_USAGE: &str = "/allow <rule> lets a kind of call run without asking, for \
this session and every later one.
  /allow Bash(brew install:*)     that command and anything after it
  /allow Bash(cargo fmt)          exactly that command
  /allow Write(~/.gnupg/**)       writing anywhere under a directory
  /allow mcp__chrome-devtools     every tool of one MCP server
A deny rule still refuses, and a protected path still asks. /permissions lists what is \
set.";

/// Where `/statusline <request>` puts the template it was given, or why it has none.
type Designed = Arc<Mutex<Option<Result<String, String>>>>;

/// A selection over the transcript's wrapped lines, as (line, column) cells. Anchoring
/// to the wrapped buffer rather than the screen keeps it put while the view scrolls.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Selection {
    anchor: (usize, usize),
    head: (usize, usize),
}

impl Selection {
    /// The word around `cell`: the run of chars sharing its class.
    fn word(text: &str, cell: (usize, usize)) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let Some(&at) = chars.get(cell.1) else {
            return Self::line(text, cell);
        };
        let mut start = cell.1;
        let mut end = cell.1;
        while start > 0 && class(chars[start - 1]) == class(at) {
            start -= 1;
        }
        while end + 1 < chars.len() && class(chars[end + 1]) == class(at) {
            end += 1;
        }
        Self {
            anchor: (cell.0, start),
            head: (cell.0, end),
        }
    }

    /// The whole line the cell sits on.
    fn line(text: &str, cell: (usize, usize)) -> Self {
        Self {
            anchor: (cell.0, 0),
            head: (cell.0, text.chars().count().saturating_sub(1)),
        }
    }

    /// The ends in document order, the far one past the cell under the pointer so both
    /// ends of a drag are included.
    fn range(&self) -> ((usize, usize), (usize, usize)) {
        let (from, to) = match self.anchor <= self.head {
            true => (self.anchor, self.head),
            false => (self.head, self.anchor),
        };
        (from, (to.0, to.1 + 1))
    }

    /// The selected columns of the wrapped line `line`, which holds `len` chars.
    pub fn on_line(&self, line: usize, len: usize) -> Option<Range<usize>> {
        let (from, to) = self.range();
        if line < from.0 || line > to.0 {
            return None;
        }
        let start = if line == from.0 { from.1.min(len) } else { 0 };
        let end = if line == to.0 { to.1.min(len) } else { len };
        (start < end).then_some(start..end)
    }
}

/// The entry and the row within its layout that a transcript line was drawn from, so a
/// copy can read that row's char origins back from the layout cache instead of the flat
/// column holding a copy of every char's origin.
#[derive(Debug, Clone, Copy)]
pub struct Source {
    pub entry: usize,
    pub row: usize,
}

/// What a drag's copy left behind: when it happened, how much it took and the cell the
/// drag ended on, which the note is drawn beside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Copied {
    pub at: Instant,
    pub chars: usize,
    /// The chars asked for, more than `chars` when the copy was cut.
    pub of: usize,
    pub cell: Position,
}

/// The question asked on opening a project the trust store does not know. Until it is
/// answered the session is in `ask` mode, since `auto` and `bypass` run code this
/// project supplies.
#[derive(Debug, Clone, PartialEq)]
pub struct TrustGate {
    /// The project root, as the store keys it.
    pub root: String,
    /// Allow rules this project's own settings files ship.
    pub rules: usize,
    /// The mode answering yes puts the session in.
    pub mode: Mode,
}

/// The child agent whose pane is open: the transcript shows its work and the prompt
/// types into it rather than into the session.
pub struct Inside {
    pub id: String,
    pub model: String,
    pub identity: String,
    pub description: String,
    entries: Arc<Mutex<Entries>>,
}

/// Word, whitespace or punctuation: a double click takes the run of one class.
fn class(c: char) -> u8 {
    match c {
        c if c.is_alphanumeric() || c == '_' => 0,
        c if c.is_whitespace() => 1,
        _ => 2,
    }
}
pub struct App {
    /// Rendered QR rows, kept only in the local pairing modal.
    pub rc_pairing: Option<Vec<String>>,
    pub rc_pairing_large: bool,
    /// The active or configured relay offered by `/remote-control`.
    pub rc_relay: Option<String>,
    pub rc_running: bool,
    pub rc_request: Option<crate::relay::Change>,
    pub native_terminal: bool,
    pub minimising: bool,
    /// Screen rows of each visible entry, filled in by the renderer.
    pub rows: Vec<(Range<u16>, usize)>,
    /// The entry under the mouse.
    pub hover: Option<usize>,
    mouse_row: Option<u16>,
    /// Entries whose badge stays up.
    pub pinned: HashSet<usize>,
    /// Tool output entries shown in full rather than collapsed.
    pub expanded: HashSet<usize>,
    /// Entries with rows folded away right now, filled in by the renderer, each to the
    /// entry a click on it opens or closes. A click anywhere else pins the badge.
    pub folds: HashMap<usize, usize>,
    /// Each entry's rows as the renderer last laid them out.
    pub drawn: crate::ui::Drawn,
    pub all_badges: bool,
    /// Clickable approval choices and the key each stands for, filled in by the renderer.
    pub buttons: Vec<(Rect, KeyCode)>,
    /// The input text's area, first visible row and wrap width, filled in by the renderer.
    pub input_area: Option<(Rect, usize, usize)>,
    /// The transcript scrollbar, filled in by the renderer when the transcript overflows.
    pub scrollbar: Option<Rect>,
    /// A left drag that started on the scrollbar is in progress.
    dragging: bool,
    /// A left drag that started in the input is selecting text.
    selecting: bool,
    /// Where a transcript selection drag was last seen, while one is under way. The
    /// terminal reports a drag only when the pointer moves, so a pointer held past the
    /// edge has to be carried on by the tick, and a wheel turned mid-drag has to take
    /// the selection with it.
    drag_at: Option<(u16, u16)>,
    /// Plain text of each wrapped transcript line, filled in by the renderer.
    pub lines: Vec<String>,
    /// How each of those lines joins the one above it, so a copy can undo the wrapping.
    pub joins: Vec<Join>,
    /// Chars at the start of each of those lines that the renderer drew rather than the
    /// text has: the entry's mark and indent, a code block's indent. A copy leaves them.
    pub margins: Vec<usize>,
    /// Where each of those lines came from, for the ones an assistant message drew.
    pub sources: Vec<Option<Source>>,
    /// Clickable code: its line, its chars and the code.
    pub copies: Vec<(usize, Range<usize>, String)>,
    pub diagrams: Vec<(usize, markdown::DiagramToggle)>,
    /// The transcript's text area, filled in by the renderer.
    pub transcript_area: Option<Rect>,
    /// The links the last frame drew over the transcript, filled in by the renderer.
    pub links: Vec<crate::links::Shown>,
    pub named_links: Vec<(usize, Range<usize>, String)>,
    pub label_links: Vec<crate::links::Shown>,
    pub link_occlusions: Vec<Rect>,
    pub reader: Option<crate::reader::Reader>,
    /// The pointer and the scroll it was last seen at: a scroll since moves the text
    /// out from under it, so the link it was on is no longer hovered.
    pointer: Option<(Position, usize)>,
    /// What a click on a link opens it with; tests swap it so no browser starts.
    opener: fn(&str) -> std::io::Result<()>,
    /// The selected span of the transcript, drawn reversed and copied by `ctrl+y`.
    pub selection: Option<Selection>,
    /// A double-clicked word copies as visible text, not markdown.
    word_selection: bool,
    /// The wrapped cell a transcript drag anchors at.
    anchor: Option<(usize, usize)>,
    /// Where a left press landed, until the pointer moves off that cell.
    press: Option<(u16, u16)>,
    /// The last press, for spotting a double or triple click.
    clicks: Option<(Instant, u16, u16, u8)>,
    /// Mouse capture is on; `/mouse` turns it off for the terminal's own selection.
    pub mouse: bool,
    /// The last drag's copy, for the note drawn where the drag ended.
    pub copied: Option<Copied>,
    pub input: Editor,
    pub input_expanded: bool,
    shell_completion: crate::shell_completion::Completion,
    /// Images pasted into the prompt, sent with it.
    attachments: Attachments,
    /// The `/` menu's highlighted row, while the menu is open.
    pub menu: Option<usize>,
    /// The project's files, for the `@` rows of the menu.
    pub files: crate::files::Finder,
    /// Submitted prompts, for `ctrl+p` and `ctrl+n`.
    pub history: History,
    pub working: bool,
    /// Prompts waiting behind the running turn, as they were typed. They are not in
    /// the transcript: a message joins the conversation when its turn starts, which is
    /// where the model sees it too.
    pub queued: Vec<String>,
    /// The call the judge is deciding, while it decides one.
    pub judging: Option<String>,
    /// The tool call waiting for approval.
    pub pending: Option<Approval>,
    /// How far the approval's command is scrolled, in wrapped lines. The renderer clamps
    /// it, and sets the other two from what it drew.
    pub approval_scroll: usize,
    /// Whether the last line of the pending command has been on screen. `y`, `a` and `p`
    /// do nothing until it has.
    pub approval_seen: bool,
    /// Lines of the command the box shows at once, for paging.
    pub approval_page: usize,
    /// The approval last drawn, and when that frame reached the screen (`None` until it
    /// has), so a key typed before or as it appears is not taken for the answer.
    pub approval_shown: Option<(u64, Option<Instant>)>,
    /// The remember key pressed once, and when the frame asking for it again reached the
    /// screen; a second press counts only once that frame has settled.
    pub armed: Option<(char, Option<Instant>)>,
    /// The trust question, until it is answered.
    pub trust_gate: Option<TrustGate>,
    /// sudo asking for a password, the front one on screen.
    pub passwords: VecDeque<askpass::Request>,
    /// What has been typed for the front one; it is never drawn.
    pub typed: Secret,
    pub scroll: usize,
    pub max_scroll: usize,
    /// Transcript viewport height, filled in by the renderer so page keys match the view.
    pub page: usize,
    pub follow: bool,
    pub spinner: usize,
    /// The wall clock second the last tick saw.
    second: u64,
    pub model: String,
    pub effort: String,
    /// Calls ask for the priority tier, for `/fast`.
    pub fast: bool,
    pub identity: String,
    pub mode: Mode,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// How fast the model is answering, for the working row.
    pub speed: Speed,
    pub last_usage: Option<Usage>,
    /// The field that broke the prompt cache, until the next clean call.
    pub cache_break: Option<String>,
    /// The hit percent of the last judged call, when it missed.
    pub cache_miss: Option<f64>,
    /// Judged calls have been missing in a row, until one hits again.
    pub cache_stalled: bool,
    pub rate_limits: Option<RateLimits>,
    /// The branch of the directory the session runs in, for the status bar.
    pub branch: Branch,
    /// When history is compacted, which is what the bar's context fill is read against.
    pub limits: Limits,
    /// The current skills, for slash suggestions and `/skills`.
    pub skills: Vec<Skill>,
    /// The session's MCP servers, for `/mcp`.
    pub mcp: Option<Arc<crate::mcp::Hub>>,
    /// The workflow definitions, for `/workflows` and `/workflow`.
    pub workflows: Found,
    /// The `/diff` pane, shown instead of the transcript while open.
    pub diff: Option<DiffView>,
    /// The child agent whose pane is open, while one is.
    pub inside: Option<Inside>,
    /// Each subagent row's area and id, filled in by the renderer so a click opens it.
    pub child_rows: Vec<(Rect, String)>,
    pub children_area: Option<Rect>,
    pub children_scroll: usize,
    /// How many things run in the background, from [`Event::Background`].
    pub background: usize,
    /// The status bar's `bg` chip, filled in by the renderer while it is drawn.
    pub chip: Option<Rect>,
    /// The progress panels' hit areas, filled in by the renderer.
    pub plan_area: Option<Rect>,
    pub monitor_area: Option<Rect>,
    pub plan_collapsed: bool,
    /// The first visible plan step, or automatic following when unset.
    pub plan_scroll: Option<usize>,
    pub monitors_collapsed: bool,
    /// The directory and branch hit area on the built-in status bar.
    pub repo_area: Option<Rect>,
    /// The background list, shown over the transcript while open.
    pub bg: Option<BgView>,
    /// The `/model` picker, shown instead of the prompt while open.
    pub picker: Option<Picker>,
    /// The `ctrl+r` search over the prompt history, shown instead of the prompt while open.
    pub search: Option<Search>,
    /// Where the Ollama server is, for asking it what it has pulled.
    pub ollama_url: String,
    /// The session's id, which names its file on disk; empty until main fills it in.
    pub session_id: String,
    /// The status bar's template, or `None` for the built-in bar.
    pub statusline: Option<statusline::Template>,
    /// The global config file, which `/statusline` and the `-default` commands save to.
    pub config_path: Option<PathBuf>,
    /// The project's `.bhai/config.toml`.
    pub project_config_path: Option<PathBuf>,
    /// The model and effort a new session starts on, before identity, resume and flags.
    pub defaults: (String, String),
    /// The model call behind `/statusline <request>`.
    pub designer: Option<Arc<dyn statusline::Design>>,
    /// Its answer, once the task it runs on has one.
    designing: Option<Designed>,
    pub quit: bool,
    /// When a first quit key was pressed; a second one within `QUIT_WINDOW` quits.
    quit_armed: Option<Instant>,
    /// The child a first ctrl+x was pressed on; a second one within `STOP_WINDOW` stops it.
    stop_armed: Option<(String, Instant)>,
    /// The draft ctrl+c last cleared, which ctrl+z puts back.
    cleared: Option<String>,
    /// `ctrl+g` asked for the draft in the user's editor; the loop that owns the
    /// terminal opens it.
    pub editing: bool,
    pub clear_pending: bool,
    /// ctrl+space dictation, when `[dictation]` is in the global config.
    #[cfg(feature = "dictation")]
    pub dictation: Option<crate::dictation::Dictation>,
    session: Arc<Session>,
}

const QUIT_WINDOW: Duration = Duration::from_secs(1);
const STOP_WINDOW: Duration = Duration::from_secs(3);

/// The commands that act on the served session through its routes, or only on this view.
const ATTACHED: &[&str] = &[
    "help",
    "context",
    "prompt-history",
    "quit",
    "exit",
    "minimise",
    "minimize",
    "tokens",
    "copy",
    "btw",
    "fork",
    "compact-then",
    "permissions",
    "skills",
    "allow",
    "trust",
    "untrust",
    "model",
    "effort",
    "fast",
    "goal",
    "plan",
    "mouse",
    "queue",
];

/// What `/context` says of an attached session: its largest items, as the export's
/// summary would, written nowhere since the history is not on this machine.
fn remote_context(profile: &serde_json::Value) -> String {
    let mut out = format!(
        "context ({}) over there: {} tokens",
        profile["identity"].as_str().unwrap_or_default(),
        profile["tokens"].as_u64().unwrap_or_default()
    );
    for item in profile["items"].as_array().into_iter().flatten().take(5) {
        out.push_str(&format!(
            "\n{:>5.1}% {:>8} tok  {} ({})",
            item["share"].as_f64().unwrap_or_default(),
            item["tokens"].as_u64().unwrap_or_default(),
            item["label"].as_str().unwrap_or_default(),
            item["method"].as_str().unwrap_or_default()
        ));
    }
    out
}

/// What of `message` cannot be done while attached, by name: `!` commands run here, as
/// do most slash commands. `skills` are the served session's, so naming one goes there.
fn refused_attached(message: &str, skills: &[Skill]) -> Option<String> {
    if shell_command(message).is_some() {
        return Some(message.trim_start()[..1].to_string());
    }
    let (name, rest) = command(message)?;
    let allowed = (ATTACHED.contains(&name) || commands::skill(name, skills).is_some())
        && !(name == "permissions" && rest.trim_start().starts_with("recover"))
        && !(name == "queue" && !rest.trim().is_empty());
    (!allowed).then(|| format!("/{name}"))
}

impl App {
    pub fn new(session: Arc<Session>) -> Self {
        session.entries().push(Entry::Info(
            "bhai · bash, read, write and edit. The mode on the prompt's border says what runs without asking; shift+tab changes it, / lists the commands. Type a task and hit enter."
                .to_string(),
        ));
        let mut app = Self {
            rc_pairing: None,
            rc_pairing_large: false,
            rc_relay: None,
            rc_running: false,
            rc_request: None,
            native_terminal: false,
            minimising: false,
            rows: Vec::new(),
            hover: None,
            mouse_row: None,
            pinned: HashSet::new(),
            expanded: HashSet::new(),
            folds: HashMap::new(),
            drawn: crate::ui::Drawn::default(),
            all_badges: false,
            buttons: Vec::new(),
            input_area: None,
            scrollbar: None,
            dragging: false,
            selecting: false,
            drag_at: None,
            lines: Vec::new(),
            joins: Vec::new(),
            margins: Vec::new(),
            sources: Vec::new(),
            copies: Vec::new(),
            diagrams: Vec::new(),
            transcript_area: None,
            links: Vec::new(),
            named_links: Vec::new(),
            label_links: Vec::new(),
            link_occlusions: Vec::new(),
            reader: None,
            pointer: None,
            opener: crate::links::launch,
            selection: None,
            word_selection: false,
            anchor: None,
            press: None,
            clicks: None,
            mouse: true,
            copied: None,
            input: Editor::default(),
            input_expanded: false,
            shell_completion: Default::default(),
            attachments: Attachments::default(),
            menu: None,
            files: crate::files::Finder::new(std::env::current_dir().unwrap_or_default()),
            history: History::default(),
            working: false,
            queued: Vec::new(),
            judging: None,
            pending: None,
            approval_scroll: 0,
            approval_seen: false,
            approval_page: 1,
            approval_shown: None,
            armed: None,
            trust_gate: None,
            passwords: VecDeque::new(),
            typed: Secret::new(),
            scroll: 0,
            max_scroll: 0,
            page: 10,
            follow: true,
            spinner: 0,
            second: 0,
            model: session.state().model,
            effort: session.state().effort,
            fast: session.state().fast,
            identity: session.state().identity,
            mode: session.state().mode,
            tokens_in: 0,
            tokens_out: 0,
            speed: Speed::default(),
            last_usage: None,
            cache_break: None,
            cache_miss: None,
            cache_stalled: false,
            rate_limits: None,
            branch: Branch::at(std::env::current_dir().unwrap_or_default()),
            limits: Limits::default(),
            skills: Vec::new(),
            mcp: None,
            workflows: Found::default(),
            diff: None,
            inside: None,
            child_rows: Vec::new(),
            children_area: None,
            children_scroll: 0,
            background: 0,
            chip: None,
            plan_area: None,
            monitor_area: None,
            plan_collapsed: false,
            plan_scroll: None,
            monitors_collapsed: false,
            repo_area: None,
            bg: None,
            picker: None,
            search: None,
            ollama_url: crate::ollama::DEFAULT_URL.to_string(),
            session_id: String::new(),
            statusline: None,
            config_path: None,
            project_config_path: None,
            defaults: (session.state().model, session.state().effort),
            designer: None,
            designing: None,
            quit: false,
            quit_armed: None,
            stop_armed: None,
            cleared: None,
            editing: false,
            clear_pending: false,
            #[cfg(feature = "dictation")]
            dictation: crate::dictation::configured(),
            session,
        };
        // An attached session was read from one already under way.
        if app.attached().is_some() {
            app.resync();
        }
        app
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        // Any other key disarms a pending stop.
        let stop_armed = self.stop_armed.take();
        if key.code == KeyCode::F(3) && key.modifiers.is_empty() {
            self.minimise();
            return;
        }
        if self.rc_pairing.is_some() {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter)
                || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
            {
                self.rc_pairing = None;
            } else if matches!(key.code, KeyCode::Char('l' | 'L'))
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                self.rc_pairing_large = !self.rc_pairing_large;
            }
            return;
        }
        if let Some(reader) = self.reader.as_mut() {
            if key.code == KeyCode::Esc {
                self.reader = None;
            } else {
                reader.key(key);
            }
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        // Attached, ctrl+c only ever detaches: what runs is the other machine's, and
        // stopping its turn is esc.
        if ctrl && key.code == KeyCode::Char('c') && self.attached().is_some() {
            self.search = None;
            self.picker = None;
            return self.confirm_quit();
        }

        // The trust question is modal and comes first: the mode it decides governs every
        // approval after it.
        if self.trust_gate.is_some() {
            match key.code {
                KeyCode::Char('y') => self.answer_trust(true),
                KeyCode::Char('n') | KeyCode::Esc => self.answer_trust(false),
                KeyCode::Char('c') | KeyCode::Char('d') if ctrl => self.quit = true,
                _ => {}
            }
            return;
        }

        if self.clear_pending {
            match key.code {
                KeyCode::Char('y') => self.clear(true),
                KeyCode::Char('n') => self.clear(false),
                KeyCode::Esc => self.clear_pending = false,
                KeyCode::Char('c') if ctrl => self.clear_pending = false,
                _ => {}
            }
            return;
        }

        // sudo is blocked on it inside a command that is already running, so it comes
        // before any approval.
        if !self.passwords.is_empty() {
            match key.code {
                KeyCode::Enter => self.answer_password(true),
                KeyCode::Esc => self.answer_password(false),
                KeyCode::Char('c') if ctrl => {
                    self.answer_password(false);
                    if self.busy() {
                        self.interrupt();
                    }
                }
                KeyCode::Char('u') if ctrl => self.typed.clear(),
                KeyCode::Backspace => self.typed.pop(),
                KeyCode::Char(c) if !ctrl => self.typed.push(c),
                _ => {}
            }
            return;
        }

        // An approval is modal: nothing else happens until it is answered.
        if self.pending.is_some() {
            self.approval_key(key.code, ctrl, false);
            return;
        }

        // The background list takes the keys while open; ctrl+s shuts it as it opened it.
        if let Some(bg) = &mut self.bg
            && !(ctrl && key.code == KeyCode::Char('c'))
        {
            let act = match key.code {
                KeyCode::Char('s') if ctrl => Act::Close,
                code => bg.on_key(code),
            };
            return self.bg_act(act);
        }

        if let Some(diff) = &mut self.diff
            && !(ctrl && key.code == KeyCode::Char('c'))
        {
            if !diff.on_key(key.code) {
                self.diff = None;
            }
            return;
        }

        // The `/model` picker takes the prompt's keys until it is answered or closed.
        if let Some(picker) = &mut self.picker
            && !(ctrl && key.code == KeyCode::Char('c'))
        {
            let default = picker.default;
            let project = picker.project;
            match picker.on_key(key.code) {
                Choice::Waiting => {}
                Choice::Closed => self.picker = None,
                Choice::Picked {
                    model,
                    effort,
                    window,
                } => {
                    self.picker = None;
                    match default {
                        true => self.save_default(&model, Some(&effort), project),
                        false => self.switch_model(model, effort, window),
                    }
                }
            }
            return;
        }

        // The history search takes every key; ctrl+c closes it, and still stops a turn.
        if let Some(search) = &mut self.search {
            if ctrl && key.code == KeyCode::Char('c') {
                self.search = None;
                if self.busy() {
                    self.interrupt();
                }
                return;
            }
            match search.on_key(key) {
                Pick::Waiting => {}
                Pick::Closed => self.search = None,
                Pick::Picked(text) => {
                    let kind = search.kind;
                    self.search = None;
                    match kind {
                        Kind::History => {
                            self.history.end_walk();
                            self.input.set(text);
                        }
                        _ => self.input.insert(&format!("{text} ")),
                    }
                    self.menu = None;
                }
            }
            return;
        }

        if shell_command(self.input.value()).is_some() {
            if key.code == KeyCode::Tab && key.modifiers.is_empty() {
                let suffix = self.suggestion();
                if !suffix.is_empty() {
                    self.input.insert(&suffix);
                    self.session.typing();
                }
                return;
            }
            self.menu = None;
        }

        // The `/` menu takes the keys that move and accept a row; everything else goes
        // on editing the prompt, which reopens the menu on the next keystroke.
        if let Some(selected) = self.menu {
            let rows = self.menu_items().len();
            match key.code {
                KeyCode::Up => {
                    self.menu = Some((selected + rows - 1) % rows);
                    return;
                }
                KeyCode::Down => {
                    self.menu = Some((selected + 1) % rows);
                    return;
                }
                KeyCode::Tab => return self.accept_menu(false),
                // Enter belongs to the menu only where the whole prompt is the command
                // it is offering. Mid-sentence it sends what was typed, as it would with
                // no menu open, and tab is what completes the name. A half typed path is
                // never worth sending, so enter always takes a file row.
                KeyCode::Enter
                    if key.modifiers.is_empty()
                        && (self.menu_alone() || self.finding().is_some()) =>
                {
                    return self.accept_menu(true);
                }
                KeyCode::Esc => {
                    self.menu = None;
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Char('c') if ctrl => {
                if self.busy() {
                    self.interrupt();
                } else if !self.input.is_empty() {
                    self.cleared = Some(self.input.take());
                } else {
                    self.confirm_quit();
                }
            }
            KeyCode::Char('d') if ctrl && self.input.is_empty() => {
                if self.busy() {
                    self.confirm_quit();
                } else {
                    self.quit = true;
                }
            }
            KeyCode::Char('z') if ctrl => {
                if let Some(draft) = self.cleared.take()
                    && self.input.is_empty()
                {
                    self.input.set(draft);
                }
            }
            // The panel's rows, in order, and then back out to the transcript.
            KeyCode::Char('o') if ctrl => self.cycle_child(),
            // Inside a pane, the child alone; ctrl+c still stops everything.
            KeyCode::Char('x') if ctrl && self.inside.is_some() => {
                let id = self.inside.as_ref().map(|inside| inside.id.clone());
                if let Some(id) = id {
                    let again = stop_armed
                        .is_some_and(|(at, when)| at == id && when.elapsed() <= STOP_WINDOW);
                    if !again {
                        self.stop_armed = Some((id, Instant::now()));
                    } else if !self.session.interrupt_child(&id) {
                        self.entries()
                            .push(Entry::Error("that subagent has finished".to_string()));
                    }
                }
            }
            // Terminals send ctrl+space as NUL, which reads as ctrl+space or ctrl+@.
            #[cfg(feature = "dictation")]
            KeyCode::Char(' ' | '@') if ctrl => self.dictate(),
            #[cfg(feature = "dictation")]
            KeyCode::Esc if self.dictation.as_mut().is_some_and(|d| d.cancel()) => {
                self.note(Entry::Info("dictation dropped".to_string()));
            }
            KeyCode::Esc if self.inside.is_some() => self.leave_child(),
            KeyCode::Esc if self.session.shell_running() => {
                self.session.stop_shells();
            }
            KeyCode::Esc if self.working => self.interrupt_turn(),
            KeyCode::Esc if self.selection.is_some() => self.selection = None,
            KeyCode::Char('b') if ctrl && self.session.background_shell() => {}
            KeyCode::F(2) => self.input_expanded = !self.input_expanded,
            KeyCode::Char('t') if ctrl => self.all_badges = !self.all_badges,
            KeyCode::Char('s') if ctrl => self.toggle_bg(),
            KeyCode::Char('l') if ctrl => self.toggle_folds(),
            KeyCode::Char('y') if ctrl => self.copy(),
            KeyCode::Char('v') if ctrl => self.paste(),
            KeyCode::Char('g') if ctrl => {
                if self.session.privacy.active() {
                    self.note(Entry::Error(
                        "external editing is unavailable in private mode".into(),
                    ));
                } else {
                    self.editing = true;
                }
            }
            KeyCode::Char('a') if ctrl && !self.input.is_empty() => self.input.select_all(),
            // With nothing drafted there is nothing in the prompt to take, so ctrl+a
            // reaches past it to the transcript, which is the thing worth taking whole.
            KeyCode::Char('a') if ctrl => self.select_transcript(),
            KeyCode::BackTab => {
                let mode = self.session.cycle_mode();
                // The only mode on offer in an untrusted project is `ask`, so say why.
                if mode == self.mode && mode == Mode::Ask {
                    self.follow = true;
                    self.note(Entry::Info(
                        "ask is the only mode here until you trust this project: /trust"
                            .to_string(),
                    ));
                }
                self.mode = mode;
            }
            // Most terminals cannot report shift+enter, so alt+enter and ctrl+j also work.
            KeyCode::Enter if !key.modifiers.is_empty() => self.input.newline(),
            KeyCode::Char('j') if ctrl => self.input.newline(),
            KeyCode::Enter => self.submit(),
            KeyCode::Char('r') if ctrl => {
                self.search = Some(Search::new(self.history.entries()));
                return;
            }
            KeyCode::Char('p') if ctrl => return self.recall(-1),
            KeyCode::Char('n') if ctrl => return self.recall(1),
            KeyCode::PageUp => self.scroll_by(-(self.page as isize)),
            KeyCode::PageDown => self.scroll_by(self.page as isize),
            // The transcript scrolls a line at a time with ctrl held, since the arrows
            // themselves belong to the prompt.
            KeyCode::Up if ctrl => self.scroll_by(-1),
            KeyCode::Down if ctrl => self.scroll_by(1),
            // Up on an empty prompt takes back what is still queued, to edit and send
            // again, before it walks the history.
            KeyCode::Up if !shift && self.input.is_empty() && !self.queued.is_empty() => {
                return self.unqueue();
            }
            // Inside a prompt of more than one row the arrows move between its rows; off
            // the top or bottom edge of it they walk the prompt history, as a shell does.
            KeyCode::Up | KeyCode::Down => {
                let delta = if key.code == KeyCode::Up { -1 } else { 1 };
                self.input.selecting(shift);
                let start = self.input_start();
                if !self.input.move_line_from(delta, self.input_width(), start) && !shift {
                    return self.recall(delta);
                }
            }
            _ => {
                if let Some(request) = input_request(key) {
                    self.input.handle(request, shift);
                    self.session.typing();
                }
            }
        }
        self.refresh_menu();
    }

    /// Bracketed paste: the text goes into the input as typed, newlines and all.
    pub fn on_paste(&mut self, text: &str) {
        if self.rc_pairing.is_some() || self.reader.is_some() {
            return;
        }
        if !self.passwords.is_empty() {
            let line = text.lines().next().unwrap_or_default();
            return line.chars().for_each(|c| self.typed.push(c));
        }
        if let Some(search) = &mut self.search
            && self.pending.is_none()
        {
            return search.insert(text);
        }
        if self.pending.is_none() && self.diff.is_none() {
            // A terminal pastes nothing for an image, and a dropped file as its path.
            if text.trim().is_empty() && self.paste_image() {
                return;
            }
            if let Some(path) = crate::input::pasted_path(text)
                && let Ok((_, image)) = crate::tools::view_image::load(&path)
            {
                self.attach(image);
                return;
            }
            self.input.insert(text);
            self.session.typing();
            self.refresh_menu();
        }
    }

    /// Attach the clipboard's image to the prompt, if it holds one; false if not.
    fn paste_image(&mut self) -> bool {
        let Some(bytes) = clipboard::paste_image() else {
            return false;
        };
        match crate::tools::view_image::image(&bytes) {
            Ok(image) => self.attach(image),
            Err(e) => self.note(Entry::Error(format!("could not paste the image: {e}"))),
        }
        true
    }

    /// Attach `image`, as the model is sent it, and type its placeholder at the cursor.
    fn attach(&mut self, image: crate::tools::Image) {
        let image = match crate::images::prepare_image(&image) {
            Ok(prepared) => {
                if let Some(note) = prepared.note {
                    self.note(Entry::Info(note));
                }
                prepared.image
            }
            Err(e) => return self.note(Entry::Error(format!("could not attach the image: {e}"))),
        };
        let placeholder = self.attachments.add(image);
        self.input.insert(&placeholder);
        self.refresh_menu();
    }

    /// Put every prompt still queued back in the prompt box, one per line, since what is
    /// sent from there goes as one message. What the agent has already read stays sent.
    fn unqueue(&mut self) {
        let taken = self.session.unqueue();
        self.queued.clear();
        if !taken.is_empty() {
            self.input.set(taken.join("\n"));
        }
        self.menu = None;
    }

    /// Walk the prompt history: back one entry, or forward one and then to the draft the
    /// walk started from. The cursor lands at the end, ready to edit or send.
    fn recall(&mut self, delta: isize) {
        let found = match delta < 0 {
            true => self.history.prev(self.input.value()),
            false => self.history.next(),
        };
        if let Some(text) = found {
            self.input.set(text);
        }
        // A recalled `/command` must not take the arrows back for the menu, or the walk
        // would stop there. The next keystroke opens it again.
        self.menu = None;
    }

    /// The menu rows for what is typed; empty whenever the menu is shut.
    pub fn menu_items(&self) -> Vec<Item> {
        match self.menu {
            Some(_) => self.offered(),
            None => Vec::new(),
        }
    }

    /// The rows the word at the cursor would offer: commands and skills for a `/word`,
    /// files for an `@path`. A word starts with one or the other, never both.
    fn offered(&self) -> Vec<Item> {
        if shell_command(self.input.value()).is_some() {
            return Vec::new();
        }
        match self.finding() {
            Some(typed) => self.files.matches(typed),
            None => commands::matches(self.input.before(), &self.skills),
        }
    }

    /// The path being typed after an `@`, when it is.
    fn finding(&self) -> Option<&str> {
        if shell_command(self.input.value()).is_some() {
            return None;
        }
        crate::files::typing(self.input.before())
    }

    /// The suffix that `tab` would fill in, drawn grey only at the end of the prompt.
    pub fn suggestion(&mut self) -> String {
        if self.input.cursor() != self.input.value().chars().count() {
            return String::new();
        }
        if let Some(command) = shell_command(self.input.value()) {
            return if self.input.selection().is_none() {
                self.shell_completion.suffix(command)
            } else {
                String::new()
            };
        }
        let items = self.menu_items();
        self.menu
            .and_then(|row| items.get(row))
            .map(|item| item.completion(self.input.before()))
            .unwrap_or_default()
    }

    /// Update slash suggestions without changing the conversation.
    pub fn set_skills(&mut self, skills: Vec<Skill>) {
        self.session.set_skills(skills.clone());
        self.skills = skills;
        self.refresh_menu();
    }

    /// Open the menu on anything that matches, keeping the highlighted row in range.
    /// An edit that matches nothing shuts it, and the next one can open it again.
    fn refresh_menu(&mut self) {
        if self.finding().is_some() {
            self.files.want();
        }
        let rows = self.offered().len();
        self.menu = (rows > 0).then(|| self.menu.unwrap_or(0).min(rows - 1));
    }

    /// Whether the `/word` the menu is offering for is the whole prompt, which is what
    /// makes it a command about to run rather than a name being written into a sentence.
    fn menu_alone(&self) -> bool {
        let value = self.input.value();
        commands::typing(self.input.before())
            .is_some_and(|typed| typed.chars().count() + 1 == value.chars().count())
    }

    /// Enter or tab on a menu row: the name replaces the `/word` being typed, wherever
    /// in the prompt that is. A command typed on its own, and only then, runs straight
    /// away; one in the middle of a sentence is a name being completed, not a command.
    fn accept_menu(&mut self, run: bool) {
        let items = self.menu_items();
        let Some(item) = self.menu.and_then(|row| items.get(row)) else {
            return;
        };
        let Some(typed) = item.typed(self.input.before()) else {
            return;
        };
        let more = item.takes_input();
        let alone = self.menu_alone();
        let end = self.input.cursor();
        let start = end - typed.chars().count() - 1;
        self.input
            .splice(start..end, &(item.label() + if more { " " } else { "" }));
        self.menu = None;
        if run && !more && alone {
            self.submit();
        }
    }

    /// Returns whether the screen needs a redraw.
    pub fn on_mouse(&mut self, mouse: MouseEvent) -> bool {
        if self.rc_pairing.is_some() {
            return false;
        }
        if let Some(reader) = self.reader.as_mut() {
            return reader.mouse(mouse);
        }
        let at = Position::new(mouse.column, mouse.row);
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if self.plan_area.is_some_and(|area| area.contains(at)) {
                self.plan_collapsed = !self.plan_collapsed;
                self.plan_scroll = None;
                return true;
            }
            if self.monitor_area.is_some_and(|area| area.contains(at)) {
                self.monitors_collapsed = !self.monitors_collapsed;
                return true;
            }
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) && self.pending.is_none() {
            // The picker and search take every key, ctrl+s too, and draw no list over them.
            let prompt_taken = self.picker.is_some() || self.search.is_some();
            if !prompt_taken && self.chip.is_some_and(|chip| chip.contains(at)) {
                self.toggle_bg();
                return true;
            }
            if let Some(bg) = self
                .bg
                .as_mut()
                .filter(|bg| bg.area.is_some_and(|area| area.contains(at)))
            {
                let act = bg.click(mouse.column, mouse.row);
                self.bg_act(act);
                return true;
            }
        }
        // With an approval up, clicks still reach its buttons.
        if let Some(diff) = self.diff.as_mut().filter(|_| self.pending.is_none()) {
            return diff_mouse(diff, mouse);
        }
        if let Some(area) = self.plan_area.filter(|area| area.contains(at))
            && matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
        {
            if !self.plan_collapsed
                && let Some(plan) = self.plan()
            {
                let rows = area.height.saturating_sub(2) as usize;
                let top = self.plan_top(&plan, rows);
                let max = plan.steps.len().saturating_sub(rows);
                self.plan_scroll = Some(match mouse.kind {
                    MouseEventKind::ScrollUp => top.saturating_sub(WHEEL_LINES),
                    _ => top.saturating_add(WHEEL_LINES).min(max),
                });
            }
            return true;
        }
        if self.children_area.is_some_and(|area| area.contains(at)) {
            let max = self.children().len().saturating_sub(self.child_rows.len());
            match mouse.kind {
                MouseEventKind::ScrollUp => {
                    self.children_scroll =
                        self.children_scroll.saturating_add(WHEEL_LINES).min(max);
                    return true;
                }
                MouseEventKind::ScrollDown => {
                    self.children_scroll = self.children_scroll.saturating_sub(WHEEL_LINES);
                    return true;
                }
                _ => {}
            }
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(-(WHEEL_LINES as isize)),
            MouseEventKind::ScrollDown => self.wheel(WHEEL_LINES as isize),
            MouseEventKind::Moved => {
                self.mouse_row = Some(mouse.row);
                let before = (self.hovered_index(), self.on_chip(), self.on_repo());
                self.pointer = Some((Position::new(mouse.column, mouse.row), self.scroll));
                return self.rehover()
                    | ((self.hovered_index(), self.on_chip(), self.on_repo()) != before);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.mouse_row = Some(mouse.row);
                return self.click(mouse.column, mouse.row);
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => self.drag_to(mouse.row),
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                return self.select_to(mouse.column, mouse.row);
            }
            MouseEventKind::Drag(MouseButton::Left) if self.anchor.is_some() => {
                return self.drag_selection(mouse.column, mouse.row);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let selecting = self.selecting || self.anchor.is_some();
                self.dragging = false;
                self.selecting = false;
                self.anchor = None;
                self.drag_at = None;
                // A press and release on one cell is a click, not a drag.
                let clicked = self.press.take() == Some((mouse.column, mouse.row));
                if selecting && !clicked {
                    let at = Position::new(mouse.column, mouse.row);
                    return self.copy_selection(at) | self.rehover();
                }
                return clicked
                    && (self.click_diagram(mouse.column, mouse.row)
                        || (self
                            .label_links
                            .iter()
                            .any(|link| link.contains(Position::new(mouse.column, mouse.row)))
                            && self.click_link(mouse.column, mouse.row))
                        || self.click_copy(mouse.column, mouse.row)
                        || self.click_link(mouse.column, mouse.row)
                        || self.click_entry(mouse.row));
            }
            _ => return false,
        }
        true
    }

    /// A left click: an approval choice acts as its key, the scrollbar starts a drag,
    /// the input moves its cursor, tool output expands or collapses and any other
    /// entry pins its badge. Returns whether the screen needs a redraw.
    fn click(&mut self, x: u16, y: u16) -> bool {
        let at = Position::new(x, y);
        let button = self.buttons.iter().find(|(area, _)| area.contains(at));
        if let Some(&(_, code)) = button.filter(|_| self.pending.is_some()) {
            self.approval_key(code, false, true);
            return true;
        }
        if self.scrollbar.is_some_and(|bar| bar.contains(at)) {
            self.dragging = true;
            self.drag_to(y);
            return true;
        }
        // A click on a subagent row goes inside it, and on the open one comes back out.
        if let Some(id) = self
            .child_rows
            .iter()
            .find(|(area, _)| area.contains(at))
            .map(|(_, id)| id.clone())
        {
            self.open_child(&id);
            return true;
        }
        if let Some((area, top, width)) = self.input_area.filter(|(area, ..)| area.contains(at)) {
            if self.input.is_empty() {
                return false;
            }
            self.input.selecting(false);
            let row = top + (y - area.y) as usize;
            self.input
                .place_from(row, (x - area.x) as usize, width, self.input_start());
            self.selecting = true;
            return true;
        }
        // Whether it turns out to be a click is known only when the button comes up.
        self.press = Some((x, y));
        let Some(cell) = self.cell_at(x, y) else {
            return false;
        };
        self.anchor = Some(cell);
        let control = self
            .diagrams
            .iter()
            .any(|(_, toggle)| toggle.row == cell.0 && toggle.chars.contains(&cell.1));
        let count = if control { 1 } else { self.click_count(x, y) };
        // A single press drops the old selection; a drag builds the new one.
        self.word_selection = count == 2;
        self.selection = match count {
            2 => Some(Selection::word(&self.lines[cell.0], cell)),
            3 => Some(Selection::line(&self.lines[cell.0], cell)),
            _ => None,
        };
        if count > 1 {
            self.press = None;
        }
        true
    }

    /// The web link under the pointer, unless the transcript has scrolled since it moved.
    fn hovered_index(&self) -> Option<usize> {
        let (at, _) = self.pointer.filter(|(_, scroll)| *scroll == self.scroll)?;
        self.label_links
            .iter()
            .chain(&self.links)
            .position(|link| link.contains(at) && crate::links::openable(&link.target))
    }

    pub fn hovered_link(&self) -> Option<&crate::links::Shown> {
        self.hovered_index()
            .and_then(|index| self.label_links.iter().chain(&self.links).nth(index))
    }

    /// Whether the pointer was last seen in `area`, however the transcript has scrolled.
    pub fn pointing_at(&self, area: Rect) -> bool {
        self.pointer.is_some_and(|(at, _)| area.contains(at))
    }

    fn on_chip(&self) -> bool {
        self.chip.is_some_and(|chip| self.pointing_at(chip))
    }

    fn on_repo(&self) -> bool {
        self.repo_area.is_some_and(|area| self.pointing_at(area))
    }

    /// Open the background list on what runs now, or shut it.
    fn toggle_bg(&mut self) {
        self.bg = match self.bg.take() {
            Some(_) => None,
            None => {
                self.diff = None;
                let rows = self.session.background();
                self.background = rows.len();
                Some(BgView::new(rows))
            }
        };
    }

    /// Read what runs into the open background list.
    fn refresh_bg(&mut self) {
        if let Some(bg) = &mut self.bg {
            let rows = self.session.background();
            self.background = rows.len();
            bg.refresh(rows);
        }
    }

    /// Do what a key or click on the background list asked.
    fn bg_act(&mut self, act: Act) {
        match act {
            Act::None => {}
            Act::Close => self.bg = None,
            Act::Child(id) => {
                self.bg = None;
                if self.inside.as_ref().is_none_or(|open| open.id != id) {
                    self.open_child(&id);
                }
            }
            Act::Kill(id) => self.stop_background(Some(background::Kind::Bash), &id.to_string()),
            Act::Cancel(id) => self.stop_background(Some(background::Kind::Schedule), &id),
            Act::Monitor(id) => self.stop_background(Some(background::Kind::Monitor), &id),
        }
    }

    /// Stop one background row, from the list or `/bg kill`, and say how it went.
    fn stop_background(&mut self, kind: Option<background::Kind>, id: &str) {
        self.note(match self.session.stop_background(kind, id) {
            Ok(said) => Entry::Info(said),
            Err(e) => Entry::Error(e.to_string()),
        });
        self.refresh_bg();
    }

    /// `/bg` lists what runs in the background; `/bg kill [kind] <id>` stops one.
    fn bg_command(&mut self, rest: &str) {
        let rest = rest.trim();
        let (verb, args) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(verb, args)| (verb, args.trim()));
        match (verb, args) {
            ("" | "list", "") => {
                let rows = self.session.background();
                self.background = rows.len();
                let report = background::report(&rows, std::time::SystemTime::now());
                self.note(Entry::Info(report));
            }
            ("kill", args) => match background::target(args) {
                Ok((kind, id)) => self.stop_background(kind, &id),
                Err(usage) => self.note(Entry::Error(usage)),
            },
            _ => self.note(Entry::Error(background::BG_USAGE.to_string())),
        }
    }

    /// The release of a click on a web link, with nothing selected: it opens in the
    /// browser. Returns whether it was one.
    fn click_link(&mut self, x: u16, y: u16) -> bool {
        if self.selection.is_some() {
            return false;
        }
        let at = Position::new(x, y);
        let Some(link) = self
            .label_links
            .iter()
            .chain(&self.links)
            .find(|link| link.contains(at) && crate::links::openable(&link.target))
        else {
            return false;
        };
        if let Some(path) = crate::links::markdown_path(&link.target) {
            match crate::reader::Reader::open(&path) {
                Ok(reader) => {
                    self.follow = false;
                    self.reader = Some(reader);
                }
                Err(err) => self.note(Entry::Error(format!("opening {}: {err}", path.display()))),
            }
        } else if let Err(err) = crate::links::open(&link.target, self.opener) {
            self.note(Entry::Error(err));
        }
        true
    }

    fn click_diagram(&mut self, x: u16, y: u16) -> bool {
        if self.selection.is_some() {
            return false;
        }
        let Some((line, column)) = self.cell_at(x, y) else {
            return false;
        };
        let Some((entry, toggle)) = self
            .diagrams
            .iter()
            .find(|(_, toggle)| toggle.row == line && toggle.chars.contains(&column))
        else {
            return false;
        };
        self.drawn
            .toggle_diagram(*entry, toggle.block, toggle.source);
        self.follow = false;
        true
    }

    /// A click on code: it goes on the clipboard, said beside the click the way a
    /// drag's copy is. Returns whether it was one.
    fn click_copy(&mut self, x: u16, y: u16) -> bool {
        let Some((line, column)) = self.cell_at(x, y) else {
            return false;
        };
        let Some((_, _, code)) = self
            .copies
            .iter()
            .find(|(at, chars, _)| *at == line && chars.contains(&column))
        else {
            return false;
        };
        let of = code.chars().count();
        match clipboard::copy(code) {
            Ok(chars) => {
                self.copied = Some(Copied {
                    at: Instant::now(),
                    chars,
                    of,
                    cell: Position::new(x, y),
                })
            }
            Err(err) => self.note(Entry::Error(format!("copy failed: {err}"))),
        }
        true
    }

    /// The release of a click that never moved: the failure the last turn ended on runs
    /// that turn again, an entry with rows folded away expands or collapses and any
    /// other pins its badge. Returns whether the screen needs a redraw.
    fn click_entry(&mut self, y: u16) -> bool {
        let Some(entry) = self.entry_at(y) else {
            return false;
        };
        if self.retryable() == Some(entry) {
            self.retry();
            return true;
        }
        let (set, entry) = match self.folds.get(&entry) {
            Some(&fold) => (&mut self.expanded, fold),
            None => (&mut self.pinned, entry),
        };
        if !set.remove(&entry) {
            set.insert(entry);
        }
        true
    }

    /// Every entry with rows folded away opens, or, when all of them already are, closes.
    fn toggle_folds(&mut self) {
        let owners: HashSet<usize> = self.folds.values().copied().collect();
        if owners.is_subset(&self.expanded) {
            self.expanded.retain(|entry| !owners.contains(entry));
        } else {
            self.expanded.extend(owners);
        }
    }

    /// The wrapped transcript line and column under a screen cell, clamped to the last
    /// line so a drag past the end still selects.
    fn cell_at(&self, x: u16, y: u16) -> Option<(usize, usize)> {
        let area = self
            .transcript_area
            .filter(|area| area.contains(Position::new(x, y)))?;
        let last = self.lines.len().checked_sub(1)?;
        let line = (self.scroll + (y - area.y) as usize).min(last);
        let column = (x - area.x) as usize;
        Some((line, crate::wrap::char_at(&self.lines[line], column)))
    }

    /// Presses in a row on the same cell: 1, 2 or 3, then round again.
    fn click_count(&mut self, x: u16, y: u16) -> u8 {
        let now = Instant::now();
        let count = match self.clicks {
            Some((at, cx, cy, n)) if (cx, cy) == (x, y) && now - at < MULTI_CLICK => n % 3 + 1,
            _ => 1,
        };
        self.clicks = Some((now, x, y, count));
        count
    }

    /// The transcript cell a drag is over, with the pointer allowed to be outside the
    /// transcript: a drag is how a selection runs past what is on screen, so above the
    /// transcript is the top line in view and below it the bottom one. Past the bottom
    /// takes the whole line and past the top takes none of it, so the lines a drag has
    /// travelled over are the ones it holds.
    fn drag_cell(&self, x: u16, y: u16) -> Option<(usize, usize)> {
        let area = self.transcript_area?;
        let last = self.lines.len().checked_sub(1)?;
        let row = y.clamp(area.y, area.bottom().saturating_sub(1));
        let line = (self.scroll + (row - area.y) as usize).min(last);
        let column = match y {
            _ if y < area.y => 0,
            _ if y >= area.bottom() => self.lines[line].chars().count(),
            _ => crate::wrap::char_at(
                &self.lines[line],
                x.clamp(area.x, area.right()).saturating_sub(area.x) as usize,
            ),
        };
        Some((line, column))
    }

    /// Lines to scroll for a selection drag at this row, away from the edge it is on.
    /// Reaching the first or last row in view is enough to start it, since that is where
    /// a drag runs out of transcript; a row is a line, so the further past the edge the
    /// pointer goes the faster the view moves under it.
    fn edge_scroll(&self, y: u16) -> isize {
        let Some(area) = self.transcript_area else {
            return 0;
        };
        let last = area.bottom().saturating_sub(1);
        match y {
            _ if y <= area.y => -((1 + (area.y - y) as isize).min(EDGE_LINES)),
            _ if y >= last => (1 + (y - last) as isize).min(EDGE_LINES),
            _ => 0,
        }
    }

    /// `ctrl+a` with nothing drafted: the whole transcript, from its first cell to the
    /// last cell of its last line. Only the part in view is highlighted; `ctrl+y` takes
    /// the lot.
    fn select_transcript(&mut self) {
        let Some(last) = self.lines.len().checked_sub(1) else {
            return;
        };
        self.word_selection = false;
        self.selection = Some(Selection {
            anchor: (0, 0),
            head: (last, self.lines[last].chars().count()),
        });
    }

    /// Scroll the transcript, taking a selection drag under way with it: the pointer has
    /// not moved, so the cell under it is whatever the wheel has just brought there.
    fn wheel(&mut self, delta: isize) {
        self.scroll_by(delta);
        if let Some((x, y)) = self.drag_at {
            self.extend_selection(x, y, 0);
        }
    }

    /// Extend the transcript selection to the cell under the pointer, scrolling the view
    /// when the pointer has left it. Returns whether the screen needs a redraw.
    fn drag_selection(&mut self, x: u16, y: u16) -> bool {
        // A drag reported on the press cell has not moved yet, so it is still a click.
        if self.press == Some((x, y)) {
            return false;
        }
        self.press = None;
        self.drag_at = Some((x, y));
        let step = self.edge_scroll(y);
        self.extend_selection(x, y, step)
    }

    /// Scroll by `step` and take the selection to where that leaves the pointer.
    /// Returns whether the screen needs a redraw.
    fn extend_selection(&mut self, x: u16, y: u16, step: isize) -> bool {
        let before = self.scroll;
        if step != 0 {
            self.scroll_by(step);
        }
        let scrolled = self.scroll != before;
        let (Some(anchor), Some(head)) = (self.anchor, self.drag_cell(x, y)) else {
            return scrolled;
        };
        self.word_selection = false;
        let selection = Some(Selection { anchor, head });
        std::mem::replace(&mut self.selection, selection) != selection || scrolled
    }

    /// The selected transcript text. Double-clicked words copy as visible text; other
    /// assistant selections as markdown. Screen text has trailing spaces and margins
    /// trimmed and the rows the wrap broke back on one line.
    pub fn selected_text(&self) -> Option<String> {
        let selection = self.selection?;
        let (from, to) = selection.range();
        let last = to.0.min(self.lines.len().checked_sub(1)?);
        let mut parts: Vec<(Join, String)> = Vec::new();
        let mut line = from.0;
        while line <= last {
            let entry = (!self.word_selection)
                .then(|| self.source_at(line))
                .flatten();
            let mut end = line;
            while entry.is_some() && end < last && self.source_at(end + 1) == entry {
                end += 1;
            }
            match entry.and_then(|entry| self.markdown_of(selection, entry, line..end + 1)) {
                Some(text) => parts.push((self.join_at(line), text)),
                None => {
                    for line in line..=end {
                        parts.push((self.join_at(line), self.screen_text(selection, line)));
                    }
                }
            }
            line = end + 1;
        }
        if parts.iter().all(|(_, part)| part.is_empty()) {
            return None;
        }
        let mut text = String::new();
        for (index, (join, part)) in parts.iter().enumerate() {
            match index {
                0 => text.push_str(part),
                _ => join.append(&mut text, part),
            }
        }
        Some(text)
    }

    /// The entry whose markdown drew transcript line `line`.
    fn source_at(&self, line: usize) -> Option<usize> {
        self.sources.get(line)?.as_ref().map(|source| source.entry)
    }

    /// The markdown of `entry` under the selected part of `lines`, or `None` when the
    /// selection covers none of its text.
    fn markdown_of(
        &self,
        selection: Selection,
        entry: usize,
        lines: Range<usize>,
    ) -> Option<String> {
        let (mut lo, mut hi) = (usize::MAX, 0);
        for line in lines {
            let Some(Some(source)) = self.sources.get(line) else {
                continue;
            };
            let origins = self.drawn.origins(source.entry, source.row);
            let Some(range) = selection.on_line(line, origins.len()) else {
                continue;
            };
            for origin in origins[range].iter().flatten() {
                lo = lo.min(origin.start);
                hi = hi.max(origin.end);
            }
        }
        if lo >= hi {
            return None;
        }
        let entries = self.entries();
        let Some(Entry::Assistant(text) | Entry::Commentary(text)) = entries.list.get(entry) else {
            return None;
        };
        let text = crate::wrap::readable(text);
        Some(markdown::excerpt(&text, lo..hi).to_string())
    }

    /// The selected part of transcript line `line` as it reads on screen, less its
    /// margin and trailing spaces.
    fn screen_text(&self, selection: Selection, line: usize) -> String {
        let chars = self.lines[line].chars().count();
        let range = selection.on_line(line, chars).unwrap_or(0..0);
        let margin = self.margins.get(line).copied().unwrap_or(0);
        let start = range.start.max(margin);
        let part: String = self.lines[line]
            .chars()
            .skip(start)
            .take(range.end.saturating_sub(start))
            .collect();
        part.trim_end().to_string()
    }

    /// How transcript line `line` joins the one above it. A renderer that has not run
    /// says nothing, so the line stands on its own.
    fn join_at(&self, line: usize) -> Join {
        self.joins.get(line).copied().unwrap_or_default()
    }

    /// Extend the input's selection to the char under the pointer. The anchor lands on
    /// the char the drag started at, since the cursor is still there.
    /// Returns whether the screen needs a redraw.
    fn select_to(&mut self, x: u16, y: u16) -> bool {
        let Some((area, top, width)) = self.input_area else {
            return false;
        };
        self.input.selecting(true);
        let row = top + y.saturating_sub(area.y) as usize;
        self.input.place_from(
            row,
            x.saturating_sub(area.x) as usize,
            width,
            self.input_start(),
        );
        true
    }

    /// What `ctrl+y` copies: the transcript selection, else the input's own selection,
    /// else the whole input.
    fn copy_text(&self) -> String {
        self.selected_text()
            .or_else(|| self.input.selected())
            .unwrap_or_else(|| self.input.value().to_string())
    }

    /// `ctrl+y`: copy the selection, or the whole input when nothing is selected.
    fn copy(&mut self) {
        let text = self.copy_text();
        if text.is_empty() {
            return;
        }
        let of = text.chars().count();
        match clipboard::copy(&text) {
            Ok(chars) => self.note(Entry::Info(clipboard::said(chars, of))),
            Err(err) => self.note(Entry::Error(format!("copy failed: {err}"))),
        }
    }

    /// What the end of a drag copies on its own: the selection it just made, and nothing
    /// when it made none, since a click must not put the whole input on the clipboard.
    /// It says so beside where the drag ended rather than in the transcript, which a
    /// drag has no business writing to. Returns whether the screen needs a redraw.
    fn copy_selection(&mut self, at: Position) -> bool {
        let Some(text) = self.selected_text().or_else(|| self.input.selected()) else {
            return false;
        };
        if text.is_empty() {
            return false;
        }
        let of = text.chars().count();
        match clipboard::copy(&text) {
            Ok(chars) => {
                self.copied = Some(Copied {
                    at: Instant::now(),
                    chars,
                    of,
                    cell: at,
                })
            }
            Err(err) => self.note(Entry::Error(format!("copy failed: {err}"))),
        }
        true
    }

    /// `ctrl+v`: insert what a clipboard command reads back. The terminal's own paste
    /// arrives as a bracketed paste instead, which needs no clipboard command.
    fn paste(&mut self) {
        if self.paste_image() {
            return;
        }
        match clipboard::paste() {
            Some(text) => self.input.insert(&text),
            None => self.note(Entry::Info(
                "no clipboard reader here; use the terminal's own paste".to_string(),
            )),
        }
    }

    /// ctrl+space: start recording, or stop and transcribe into the prompt.
    #[cfg(feature = "dictation")]
    fn dictate(&mut self) {
        if self.session.privacy.active() {
            self.note(Entry::Error(
                "dictation is unavailable in private mode".into(),
            ));
            return;
        }
        let Some(dictation) = &mut self.dictation else {
            return self.note(Entry::Info(
                "dictation is off: add a [dictation] table to ~/.config/bhai/config.toml"
                    .to_string(),
            ));
        };
        if let Err(e) = dictation.toggle() {
            self.note(Entry::Error(format!("dictation: {e}")));
        }
    }

    /// The transcript, at the cursor, once the transcriber has one.
    #[cfg(feature = "dictation")]
    fn heard(&mut self) -> bool {
        let Some(heard) = self.dictation.as_mut().and_then(|d| d.poll()) else {
            return false;
        };
        match heard {
            Ok(text) => {
                // Spoken words run on from typed ones with a space between.
                let gap = self.input.before().ends_with(|c: char| !c.is_whitespace());
                self.input
                    .insert(&format!("{}{text}", if gap { " " } else { "" }));
                self.refresh_menu();
            }
            Err(e) => self.note(Entry::Error(format!("dictation: {e}"))),
        }
        true
    }

    /// What the user's editor left of the draft, or why it left nothing.
    pub fn edited(&mut self, result: anyhow::Result<String>) {
        match result {
            Ok(text) => {
                self.input.set(text);
                self.refresh_menu();
            }
            Err(err) => self.note(Entry::Error(format!("editor: {err:#}"))),
        }
    }

    /// Scroll in proportion to where row `y` sits on the scrollbar.
    fn drag_to(&mut self, y: u16) {
        let Some(bar) = self.scrollbar else {
            return;
        };
        let track = bar.height.saturating_sub(1).max(1) as usize;
        let offset = y.saturating_sub(bar.y).min(bar.height.saturating_sub(1)) as usize;
        let target = (offset * self.max_scroll + track / 2) / track;
        self.scroll_by(target as isize - self.scroll as isize);
    }

    /// The entry drawn on screen row `y`.
    /// The width the input wraps at, from the last frame; a wide default before one.
    fn input_width(&self) -> usize {
        self.input_area.map_or(80, |(.., width)| width)
    }

    pub fn input_start(&self) -> usize {
        if self.inside.is_none() && self.attached().is_none() {
            self.input.shell_prefix_len()
        } else {
            0
        }
    }

    /// Rows the input draws on at that width.
    #[cfg(test)]
    fn input_rows(&self) -> usize {
        self.input
            .rows_from(self.input_width(), self.input_start())
            .len()
    }

    pub fn entry_at(&self, y: u16) -> Option<usize> {
        self.rows
            .iter()
            .find(|(rows, _)| rows.contains(&y))
            .map(|(_, entry)| *entry)
    }

    /// Point the hover at the entry under the mouse; true when that changed.
    pub fn rehover(&mut self) -> bool {
        let hover = self.mouse_row.and_then(|y| self.entry_at(y));
        std::mem::replace(&mut self.hover, hover) != hover
    }

    /// UI state for a published event; the session has already updated the entries.
    pub fn on_event(&mut self, event: Event) {
        match event {
            // Messages from any consumer (this TUI or the debug server) land here.
            Event::User(_) | Event::Automatic { steered: false, .. } => {
                self.follow = true;
                self.working = true;
                // Nothing waits unless a turn runs, so a user message with a queue
                // behind it is the front of that queue starting, and it has just
                // joined the transcript as the entry the model will see.
                if !self.queued.is_empty() {
                    self.queued.remove(0);
                }
            }
            Event::PromptEdited { text, images } => {
                let text = self.attachments.restore(&text, images);
                if self.input.is_empty() {
                    self.input.set(text);
                } else {
                    self.input.set(format!("{text}\n{}", self.input.value()));
                }
                self.follow = true;
            }
            // The same for a `/compact`, which starts a turn of its own.
            Event::Compacting(_) => {
                self.working = true;
                if !self.queued.is_empty() {
                    self.queued.remove(0);
                }
            }
            // The same, between the steps of the turn already running.
            Event::Steered(_) | Event::Automatic { steered: true, .. } => {
                self.follow = true;
                if !self.queued.is_empty() {
                    self.queued.remove(0);
                }
            }
            // The position is the length of the queue the prompt joined. Scrolling to it
            // is what a submitted prompt does, queued or not.
            Event::Queued { position, text } => {
                self.follow = true;
                // The position is the length of the queue the prompt joined, so a
                // prompt from another consumer this never saw still leaves no gap.
                self.queued.truncate(position.saturating_sub(1));
                self.queued.push(text);
            }
            // The queue survives an interrupt, so the panel keeps showing it; the
            // front of it starts as soon as the cancelled turn ends.
            Event::Interrupted => self.judging = None,
            Event::Approval {
                id,
                tool,
                command,
                preview,
                offers,
            } => {
                self.pending = Some(Approval {
                    id,
                    tool,
                    command,
                    preview,
                    offers,
                    risk: Default::default(),
                });
                self.reset_approval_view();
            }
            Event::Resolved { id, .. } if self.pending.as_ref().is_some_and(|p| p.id == id) => {
                self.pending = None;
            }
            // Attached, the session started from the served one's totals, so they are
            // read from it rather than summed from what arrived since.
            Event::Usage(usage) => {
                match self.attached() {
                    Some(_) => (self.tokens_in, self.tokens_out) = self.session.totals(),
                    None => {
                        self.tokens_in += usage.input;
                        self.tokens_out += usage.output;
                    }
                }
                self.last_usage = Some(usage);
            }
            // The bar reads its context fill from the last call, which compaction and
            // `/clear` leave behind until the next one.
            Event::Compacted { freed, .. } => {
                if let Some(usage) = &mut self.last_usage {
                    usage.shrink(freed);
                }
            }
            Event::Cleared => self.last_usage = None,
            Event::Sending(tokens) => self.speed.sending(Instant::now(), tokens),
            Event::Streaming(on) => match on {
                true => self.speed.start(Instant::now()),
                false => self.speed.end(Instant::now()),
            },
            Event::Output(sample) => self.speed.observe(Instant::now(), sample),
            Event::Input(sample) => self.speed.evaluated(sample),
            // Children count towards the status bar total, not the cache rate.
            Event::ChildUsage(usage) => match self.attached() {
                Some(_) => (self.tokens_in, self.tokens_out) = self.session.totals(),
                None => {
                    self.tokens_in += usage.input;
                    self.tokens_out += usage.output;
                }
            },
            Event::Cache(found) => self.cache_break = found.map(|f| f.field),
            Event::CacheHit(hit) => {
                self.cache_miss = hit
                    .hit_ratio
                    .filter(|_| hit.miss())
                    .map(|ratio| ratio * 100.0);
                self.cache_stalled &= hit.miss();
            }
            Event::CacheStalled(_) => self.cache_stalled = true,
            Event::RateLimits(limits) => self.rate_limits = Some(limits),
            Event::Mode(mode) => self.mode = mode,
            Event::Model { model, effort } => {
                self.model = model;
                self.effort = effort;
            }
            Event::Fast(on) => self.fast = on,
            // A child's report opened a turn nobody typed. Deliberately not `follow`:
            // a landing report must not yank a scrolled-up reader to the bottom.
            Event::Resumed(_) => self.working = true,
            Event::Judging(what) => self.judging = what,
            Event::TurnEnd => {
                self.working = false;
                self.judging = None;
            }
            Event::Background(count) => {
                self.background = count;
                self.refresh_bg();
            }
            _ => {}
        }
    }

    /// Reload from the session what the event stream would have set. A consumer that
    /// falls behind has events dropped, not delayed, so the parts of the view that are a
    /// running total of events would stay wrong until the next turn: whether a turn is
    /// running, what is waiting for an answer, the mode, the model, the queue, the token
    /// counts and what the bar reads off the last call. Attached, the skills too, which
    /// are the served session's.
    pub fn resync(&mut self) {
        let state = self.session.state();
        (self.tokens_in, self.tokens_out) = self.session.totals();
        self.last_usage = state.last_usage;
        self.rate_limits = state.rate_limits;
        self.working = state.working;
        let readout = state.readout;
        readout.replay(&mut self.speed, Instant::now());
        self.cache_break = readout.cache_break;
        self.cache_miss = readout
            .cache_hit
            .and_then(|hit| hit.hit_ratio.filter(|_| hit.miss()))
            .map(|ratio| ratio * 100.0);
        self.cache_stalled = readout.cache_stalled;
        self.judging = readout.judging;
        if self.attached().is_some() {
            self.skills = self.session.skills();
            self.refresh_menu();
        }
        self.queued = state.queued;
        self.pending = state.pending;
        self.reset_approval_view();
        self.mode = state.mode;
        self.model = state.model;
        self.effort = state.effort;
        self.fast = state.fast;
        self.identity = state.identity;
        self.background = self.session.background().len();
    }

    /// The frame just drawn is on screen, so an approval in it starts settling now.
    pub fn drawn(&mut self) {
        if let Some((_, at @ None)) = &mut self.approval_shown {
            *at = Some(Instant::now());
        }
        if let Some((_, at @ None)) = &mut self.armed {
            *at = Some(Instant::now());
        }
    }

    /// Move on what moves by itself; returns whether any of it shows, so an idle session
    /// is not drawn again every tick.
    pub fn tick(&mut self) -> bool {
        let mut changed = self.branch.refresh();
        if self.busy() {
            self.spinner = self.spinner.wrapping_add(1);
            changed = true;
        }
        // The countdowns on the bar, a status line's clock and the copy note are read off
        // the wall clock when drawn, so a new second may change what they say.
        let second = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if second != self.second {
            self.second = second;
            // The open list's output tails and ages move on with the clock.
            self.refresh_bg();
            changed = true;
        }
        // A selection drag still held past the edge of the transcript, which the
        // terminal has nothing more to say about until the pointer moves again.
        if let Some((x, y)) = self.drag_at.filter(|&(_, y)| self.edge_scroll(y) != 0) {
            self.extend_selection(x, y, self.edge_scroll(y));
            changed = true;
        }
        // A command that ended, or a sudo that gave up, takes its question with it.
        if self.passwords.front().is_some_and(|r| r.reply.is_closed()) {
            self.typed.clear();
        }
        let asked = self.passwords.len();
        self.passwords.retain(|r| !r.reply.is_closed());
        changed |= self.passwords.len() != asked;
        // The backends answer on a task of their own; this is where the picker hears.
        if let Some(picker) = &mut self.picker {
            changed |= picker.poll();
        }
        #[cfg(feature = "dictation")]
        {
            changed |= self.heard();
        }
        // The walk runs on a thread of its own; an `@` typed before it finished has
        // its rows now.
        if self.files.poll() && self.finding().is_some() {
            self.refresh_menu();
            changed = true;
        }
        let designed = self
            .designing
            .as_ref()
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take());
        if let Some(designed) = designed {
            self.designing = None;
            self.follow = true;
            match designed.and_then(|t| statusline::Template::parse(&t)) {
                Ok(template) => self.set_statusline(Some(template)),
                Err(e) => self.note(Entry::Error(format!("no status line: {e}"))),
            }
            changed = true;
        }
        changed
    }

    fn submit(&mut self) {
        if self.input.value().trim().is_empty() {
            if self.inside.is_none() && !self.working && self.session.can_resume() {
                if let Err(e) = self.session.resume_turn() {
                    self.note(Entry::Error(e.to_string()));
                }
            }
            return;
        }
        let raw = self.input.take();
        let message = raw.trim().to_string();
        let images = self.attachments.take(&message);
        self.selection = None;
        self.menu = None;
        if kept_out(&raw)
            || self.session.privacy.active()
            || self.attached().is_some()
            || message.starts_with("/private")
            || (self.inside.is_none() && message == "/prompt-history")
        {
            self.history.end_walk();
        } else if let Err(e) = {
            self.session.privacy.track(&message);
            self.session
                .privacy
                .public(|| self.history.push_owned(&message, Some(&self.session_id)))
        } {
            self.note(Entry::Error(format!("could not save prompt history: {e}")));
        }
        // Inside a child's pane the prompt types into that child, not the session, so
        // none of the commands below apply.
        if let Some(id) = self.inside.as_ref().map(|inside| inside.id.clone()) {
            self.follow = true;
            if !images.is_empty() {
                self.entries().push(Entry::Error(
                    "a subagent reads text only, so the images were not sent".to_string(),
                ));
            }
            match self.session.steer(&id, message) {
                Ok(()) => {}
                Err(e @ SubmitError::TooLong(_)) => {
                    self.entries().push(Entry::Error(e.to_string()))
                }
                Err(_) => self.entries().push(Entry::Error(
                    "that subagent has finished, so there is nothing to tell it".to_string(),
                )),
            }
            return;
        }
        if self.attached().is_some()
            && let Some(name) = refused_attached(&message, &self.skills)
        {
            self.follow = true;
            self.note(Entry::Error(format!(
                "{name} is not available while attached: it acts on this machine, not the one the session runs on"
            )));
            return;
        }
        if let Some(command) = shell_command(&message) {
            self.follow = true;
            match command.trim() {
                "" => self.note(Entry::Error(
                    "!<command> or $<command>: run a shell command".to_string(),
                )),
                command => self.session.shell(command, &self.session_id),
            }
            return;
        }
        if let Some(result) = self.session.name_command(&message) {
            self.follow = true;
            if let Err(error) = result {
                self.note(Entry::Error(error));
            }
            return;
        }
        if message == "/minimise" || message == "/minimize" {
            self.minimise();
            return;
        }
        if let Some(rest) = message.strip_prefix("/remote-control")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            match rest.trim() {
                "off" => self.rc_request = Some(crate::relay::Change::Disable),
                "status" => self.note(Entry::Info(if self.rc_running {
                    format!(
                        "remote control enabled: {}",
                        self.rc_relay.as_deref().unwrap_or_default()
                    )
                } else {
                    "remote control is off; /remote-control <relay URL> enables it".into()
                })),
                given => {
                    let relay = if given.is_empty() {
                        self.rc_relay.as_deref().unwrap_or_default()
                    } else {
                        given
                    };
                    if relay.is_empty() {
                        self.note(Entry::Error("use /remote-control <relay URL>, or set remote_control_relay in your global config; no session is shared until you enable it".into()));
                    } else {
                        match crate::relay::address(relay) {
                            Ok(relay) => {
                                self.rc_request = Some(crate::relay::Change::Enable(relay))
                            }
                            Err(error) => self.note(Entry::Error(error.to_string())),
                        }
                    }
                }
            }
            return;
        }
        if message == "/rc" {
            match self.rc_relay.as_deref().filter(|_| self.rc_running) {
                Some(relay) => {
                    match crate::relay::Identity::machine().and_then(|key| key.qr(relay)) {
                        Ok(rows) => self.rc_pairing = Some(rows),
                        Err(error) => self.note(Entry::Error(error.to_string())),
                    }
                }
                None => self.note(Entry::Error(
                    "use /remote-control <relay URL> or start bhai with --rc ADDRESS to pair remote control".into(),
                )),
            }
            return;
        }
        if message == "/remote-key-show" {
            match self.rc_relay.as_deref().filter(|relay| !relay.is_empty()) {
                Some(relay) => {
                    match crate::relay::Identity::machine().and_then(|key| key.qr(relay)) {
                        Ok(rows) => self.rc_pairing = Some(rows),
                        Err(error) => self.note(Entry::Error(error.to_string())),
                    }
                }
                None => self.note(Entry::Error(
                    "no relay set; use /remote-control <relay URL> first".into(),
                )),
            }
            return;
        }
        if message == "/remote-key-rotate" {
            match self.rc_relay.as_deref().filter(|relay| !relay.is_empty()) {
                Some(_) => self.rc_request = Some(crate::relay::Change::Rotate),
                None => self.note(Entry::Error(
                    "no relay set; use /remote-control <relay URL> first".into(),
                )),
            }
            return;
        }
        if message == "/help" {
            self.follow = true;
            self.note(Entry::Info(commands::help()));
            return;
        }
        if message == "/quit" || message == "/exit" {
            self.quit = true;
            return;
        }
        if message == "/tokens" {
            self.all_badges = !self.all_badges;
            return;
        }
        if message == "/usage" {
            self.follow = true;
            self.usage();
            return;
        }
        if let Some(rest) = message.strip_prefix("/worktrees")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            let place = crate::worktrees::Place::new(&std::env::current_dir().unwrap_or_default());
            self.note(match rest.trim() {
                "" => Entry::Info(place.list()),
                "clean" => Entry::Info(place.clean()),
                other => Entry::Error(format!("/worktrees [clean]: no `{other}`")),
            });
            return;
        }
        if message == "/copy" {
            self.follow = true;
            self.copy();
            return;
        }
        if message == "/diff" {
            let dir = std::env::current_dir().unwrap_or_default();
            self.diff = Some(DiffView::open(&dir));
            return;
        }
        if message.starts_with("/context") {
            self.export_context();
            return;
        }
        if message == "/private" {
            self.follow = true;
            #[cfg(feature = "dictation")]
            if let Some(dictation) = &mut self.dictation {
                dictation.cancel();
            }
            if let Err(error) = self.session.enable_private() {
                self.note(Entry::Error(error));
            }
            return;
        }
        if message.starts_with("/private ") {
            self.note(Entry::Error(
                "/private takes no arguments; /clear starts a new persistent conversation".into(),
            ));
            return;
        }
        if message == "/clear" {
            if self.busy() {
                self.note(Entry::Error("cannot clear while a turn runs".into()));
            } else {
                self.clear_pending = true;
            }
            return;
        }
        if let Some(question) = crate::session::btw(&message) {
            self.follow = true;
            let result = match question.is_empty() {
                true => Err("/btw <question>: ask something about the conversation".to_string()),
                false => self.session.btw(question).map_err(|e| e.to_string()),
            };
            if let Err(e) = result {
                self.note(Entry::Error(e));
            }
            return;
        }
        if message == "/fork" {
            self.follow = true;
            if let Err(e) = self.session.fork_session() {
                self.note(Entry::Error(e.to_string()));
            }
            return;
        }
        // Before `/compact`, which it starts with.
        if let Some(rest) = crate::session::compact_then(&message) {
            self.follow = true;
            if rest.is_empty() {
                self.note(Entry::Error(
                    "/compact-then <prompt>: say what to do from the compacted copy".to_string(),
                ));
                return;
            }
            let prompt = Prompt::shown_as(rest.to_string(), message.clone()).with_images(images);
            if let Err(e) = self.session.submit_forked(prompt) {
                self.note(Entry::Error(e.to_string()));
            }
            return;
        }
        if let Some(rest) = message.strip_prefix("/compact") {
            let asked = rest.trim();
            self.follow = true;
            // `Event::Compacting` says when it starts, which waits for a running turn.
            if let Err(e) = self
                .session
                .compact(Some(asked.to_string()).filter(|a| !a.is_empty()))
            {
                self.note(Entry::Error(e.to_string()));
            }
            return;
        }
        if message.starts_with("/export-debug") {
            self.export_debug();
            return;
        }
        if let Some(rest) = message.strip_prefix("/permissions recover")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            if let Err(error) = self.session.recover_authorization(rest.trim()) {
                self.note(Entry::Error(error));
            }
            return;
        }
        if message.starts_with("/permissions") {
            self.follow = true;
            self.note(Entry::Info(self.session.permissions()));
            return;
        }
        if let Some(rest) = message.strip_prefix("/allow")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            let rule = rest.trim();
            self.note(match rule.is_empty() {
                true => Entry::Info(ALLOW_USAGE.to_string()),
                false => match self.session.allow(rule) {
                    Ok(text) => Entry::Info(text),
                    Err(e) => Entry::Error(format!("{e:#}")),
                },
            });
            return;
        }
        if message == "/hooks" || message.starts_with("/hooks ") {
            self.follow = true;
            let result = match message.split_whitespace().collect::<Vec<_>>()[1..] {
                [] => self
                    .session
                    .hooks()
                    .map(|listed| format!("{listed}\n\n{HOOKS_USAGE}")),
                ["import"] => self.session.import_hooks(false),
                ["import", "project"] => self.session.import_hooks(true),
                _ => Ok(HOOKS_USAGE.to_string()),
            };
            self.note(match result {
                Ok(text) => Entry::Info(text),
                Err(e) => Entry::Error(format!("{e:#}")),
            });
            return;
        }
        if message == "/trust" || message == "/untrust" {
            self.follow = true;
            let result = match message.as_str() {
                "/trust" => self.session.trust(),
                _ => self.session.untrust(),
            };
            self.note(match result {
                Ok(text) => Entry::Info(text),
                Err(e) => Entry::Error(format!("{e:#}")),
            });
            return;
        }
        if message == crate::consolidate::UNDO {
            self.follow = true;
            let bhai = std::env::current_dir().unwrap_or_default().join(".bhai");
            self.note(match self.session.privacy.active() {
                true => Entry::Error("project memory is unavailable in private mode".into()),
                false => match crate::consolidate::undo(&bhai) {
                    Ok(text) => Entry::Info(text),
                    Err(e) => Entry::Error(e),
                },
            });
            return;
        }
        if let Some(rest) = message.strip_prefix("/as")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.note(Entry::Info(switch_notice(&self.identity, rest.trim())));
            return;
        }
        if let Some(rest) = message.strip_prefix("/model")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.model_command(rest.trim());
            return;
        }
        if let Some(rest) = message.strip_prefix("/effort")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.effort_command(rest.trim());
            return;
        }
        if let Some(rest) = message.strip_prefix("/fast")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.fast_command(rest.trim());
            return;
        }
        for (command, project) in [
            ("/model-default-global", false),
            ("/model-default-project", true),
        ] {
            if let Some(rest) = message.strip_prefix(command)
                && (rest.is_empty() || rest.starts_with(' '))
            {
                self.follow = true;
                self.model_default_command(rest.trim(), project);
                return;
            }
        }
        if let Some(rest) = message.strip_prefix("/effort-default")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.effort_default_command(rest.trim());
            return;
        }
        if let Some(rest) = message.strip_prefix("/statusline")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.statusline_command(rest.trim());
            return;
        }
        if let Some(rest) = message.strip_prefix("/mcp")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.mcp_command(rest.trim());
            return;
        }
        if message.starts_with("/workflows") {
            self.follow = true;
            self.note(Entry::Info(workflow::report(&self.workflows)));
            return;
        }
        if let Some(rest) = message.strip_prefix("/workflow")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.start_workflow(rest.trim());
            return;
        }
        if message.starts_with("/mouse") {
            self.follow = true;
            self.mouse = !self.mouse;
            self.selection = None;
            self.note(Entry::Info(mouse_notice(self.mouse)));
            return;
        }
        if message == "/prompt-history" {
            self.search = Some(Search::new(self.history.entries()));
            return;
        }
        if let Some(rest) = message.strip_prefix("/sessions")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            let dir = std::env::current_dir()
                .unwrap_or_default()
                .join(crate::sessions::DIR);
            return self.mention(&crate::sessions::list(&dir), rest.trim());
        }
        if message.starts_with("/skills") {
            self.follow = true;
            self.note(Entry::Info(skills_report(&self.skills)));
            return;
        }
        if message == "/plan" {
            self.follow = true;
            let text = self.plan().map_or("There is no plan.".to_string(), |plan| {
                format!("{}\n{}", plan.line(), plan.text())
            });
            self.note(Entry::Info(text));
            return;
        }
        if let Some(rest) = message.strip_prefix("/goal")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            // What came of it arrives as a notice from the agent.
            if let Err(e) = self.session.set_goal(rest) {
                self.note(Entry::Error(e));
            }
            return;
        }
        if let Some(rest) = message.strip_prefix("/remind")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            let result = match rest.trim() {
                "" => Err(crate::schedules::REMIND_USAGE.to_string()),
                rest => self.with_schedules(|s| {
                    let row = s.remind(rest)?;
                    Ok(format!("set {}", crate::schedules::describe(&row, s.now())))
                }),
            };
            self.note(match result {
                Ok(text) => Entry::Info(text),
                Err(e) => Entry::Error(e),
            });
            return;
        }
        if let Some(rest) = message.strip_prefix("/schedule")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            let result = self.with_schedules(|s| s.command(rest));
            self.note(match result {
                Ok(text) => Entry::Info(text),
                Err(e) => Entry::Error(e),
            });
            return;
        }
        if let Some(rest) = message.strip_prefix("/monitor")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            let words: Vec<_> = rest.split_whitespace().collect();
            match words.as_slice() {
                [] | ["list"] => {
                    self.bg = Some(BgView::new(self.session.background()));
                    self.refresh_bg();
                }
                [action @ ("pause" | "resume" | "stop" | "dismiss"), id] => {
                    let result = self.session.monitors().control(id, action);
                    self.note(match result {
                        Ok(()) => Entry::Info(format!("monitor {id}: {action}")),
                        Err(error) => Entry::Error(error),
                    });
                    self.refresh_bg();
                }
                [id] => {
                    let rows = self.session.background();
                    if rows
                        .iter()
                        .any(|r| r.kind == background::Kind::Monitor && r.id == *id)
                    {
                        let mut view = BgView::new(rows);
                        view.open = Some((background::Kind::Monitor, id.to_string()));
                        self.bg = Some(view);
                    } else {
                        self.note(Entry::Error(format!("no monitor {id}")));
                    }
                }
                _ => self.note(Entry::Error(
                    "/monitor [list|<id>] | pause|resume|stop|dismiss <id>".into(),
                )),
            }
            return;
        }
        if let Some(rest) = message.strip_prefix("/bg")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.bg_command(rest);
            return;
        }
        if let Some(rest) = message.strip_prefix("/queue")
            && (rest.is_empty() || rest.starts_with(' '))
        {
            self.follow = true;
            self.queue(rest.trim());
            return;
        }
        // `/<skill>` is the one slash form that reaches the model: it asks for the skill
        // by name, and the agent loads it through the `register_skills` tool. The transcript keeps
        // showing what was typed, not the sentence it turns into.
        let prompt = match command(&message) {
            Some((name, input)) if commands::skill(name, &self.skills).is_some() => {
                Prompt::shown_as(commands::skill_prompt(name, input), message)
            }
            Some((name, _)) => {
                self.follow = true;
                self.note(Entry::Error(format!(
                    "no command or skill called /{name}. Type / to see what there is."
                )));
                return;
            }
            None => Prompt::from(message),
        };
        // The transcript entry arrives back as `Event::User` once the session accepts it.
        if let Err(e) = self.session.submit(prompt.with_images(images)) {
            self.note(Entry::Error(e.to_string()));
        }
    }

    /// Run `f` on the session's schedules, which only run with a home directory to keep
    /// them in.
    fn with_schedules(
        &self,
        f: impl FnOnce(&crate::schedules::Schedules) -> Result<String, String>,
    ) -> Result<String, String> {
        match self.session.schedules() {
            Some(schedules) => self
                .session
                .privacy
                .public(|| f(&schedules).map_err(anyhow::Error::msg))
                .map_err(|error| error.to_string()),
            None => Err(
                "schedules are off here: there is no home directory to keep them in".to_string(),
            ),
        }
    }

    /// Schedules that will fire, for the status bar.
    pub fn scheduled(&self) -> usize {
        match self.attached() {
            Some(link) => link.scheduled.load(std::sync::atomic::Ordering::Relaxed),
            None => self.session.schedules().map_or(0, |s| s.active()),
        }
    }

    /// `/statusline` on its own shows the template and the variables; `set <template>`
    /// and `reset` change it; anything else is a request the model writes one for.
    fn statusline_command(&mut self, rest: &str) {
        if rest.is_empty() {
            let report = statusline::report(self, self.config_path.as_deref());
            self.note(Entry::Info(report));
            return;
        }
        if rest == "reset" {
            self.set_statusline(None);
            return;
        }
        if let Some(template) = rest.strip_prefix("set ") {
            match statusline::Template::parse(template.trim()) {
                Ok(template) => self.set_statusline(Some(template)),
                Err(e) => self.note(Entry::Error(format!("no status line: {e}"))),
            }
            return;
        }
        if self.designing.is_some() {
            self.note(Entry::Error(
                "a status line is already being written".to_string(),
            ));
            return;
        }
        let Some(designer) = self.designer.clone() else {
            self.note(Entry::Error(
                "no model to write a status line with here; /statusline set <template> sets one"
                    .to_string(),
            ));
            return;
        };
        let current = match &self.statusline {
            Some(template) => template.source.clone(),
            None => "none yet; the built-in bar shows bhai, the model and effort, the branch, \
ctx, the token totals, the cache rate, cache alerts, the rate limits and the hint"
                .to_string(),
        };
        let request = format!("Current template: {current}\n\nWhat the user wants: {rest}");
        let slot = Arc::new(Mutex::new(None));
        self.designing = Some(Arc::clone(&slot));
        tokio::spawn(async move {
            let designed = designer.design(&request).await;
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(designed);
        });
        self.note(Entry::Info("writing the status line…".to_string()));
    }

    /// Put `template` on the bar and in the global config, or go back to the built-in
    /// bar for `None`. Nothing changes unless it is saved.
    fn set_statusline(&mut self, template: Option<statusline::Template>) {
        if let Some(path) = &self.config_path
            && let Err(e) = crate::config::save(
                path,
                &[("statusline", template.as_ref().map(|t| t.source.as_str()))],
            )
        {
            self.note(Entry::Error(format!(
                "could not save the status line: {e:#}"
            )));
            return;
        }
        let saved = match &self.config_path {
            Some(path) => format!(", saved in {}", path.display()),
            None => String::new(),
        };
        self.note(Entry::Info(match &template {
            Some(template) => format!("status line: {}{saved}", template.source),
            None => format!("status line: the built-in one{saved}"),
        }));
        self.statusline = template;
    }

    /// `/model` on its own opens the picker, which asks each backend what it will serve
    /// and then, for a model that takes one, which effort to run it at. `/model <name>
    /// [effort]` skips both questions, for a model already known by name.
    fn model_command(&mut self, rest: &str) {
        if rest.is_empty() {
            let picker = Picker::new(&self.model, &self.effort);
            // Attached, the list is what the served session's backends serve.
            match self.attached() {
                Some(link) => picker.ask_served(
                    (link.get)("/models".to_string()),
                    &self.ollama_url,
                    format!(
                        "this machine's list; the session there runs {} and did not list its own",
                        self.model
                    ),
                ),
                None => picker.ask(&self.ollama_url),
            }
            self.picker = Some(picker);
            return;
        }
        let (name, effort) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let effort = match effort.trim() {
            "" => self.effort.clone(),
            given => given.to_string(),
        };
        // The window is the picker's to pass on, since only the backend's list says what
        // it is; named by hand, the model keeps whatever the config asked for.
        self.switch_model(name.to_string(), effort, None);
    }

    /// `/effort <level>`: the same model at another reasoning effort, keeping its
    /// thinking. On its own it says what the session runs at.
    fn effort_command(&mut self, rest: &str) {
        if crate::client::Provider::of(&self.model) == crate::client::Provider::Ollama {
            self.note(Entry::Info(model_notice(&self.model, &self.effort)));
            return;
        }
        if rest.is_empty() {
            self.note(Entry::Info(format!(
                "effort: {}. Usage: /effort <low|medium|high|xhigh>",
                self.effort
            )));
            return;
        }
        self.switch_model(self.model.clone(), rest.to_string(), None);
    }

    /// `/fast [on|off]`: the priority tier for this session's calls; on its own it flips.
    /// The session's notice says what it costs, so nothing is noted here on success.
    fn fast_command(&mut self, rest: &str) {
        let on = match rest {
            "" => !self.fast,
            "on" => true,
            "off" => false,
            _ => {
                self.note(Entry::Error("usage: /fast [on|off]".to_string()));
                return;
            }
        };
        if let Err(e) = self.session.set_fast(on) {
            self.note(Entry::Error(e.to_string()));
        }
    }

    /// The scoped default commands save for new sessions without switching this one.
    fn model_default_command(&mut self, rest: &str, project: bool) {
        if rest.is_empty() {
            let defaults = match crate::config::Config::model_defaults(
                self.config_path.as_deref(),
                self.project_config_path.as_deref().filter(|_| project),
            ) {
                Ok(defaults) => defaults,
                Err(e) => {
                    self.note(Entry::Error(format!("could not read the default: {e:#}")));
                    return;
                }
            };
            let mut picker = Picker::for_default(&defaults.0, &defaults.1);
            picker.project = project;
            picker.ask(&self.ollama_url);
            self.picker = Some(picker);
            return;
        }
        let (name, effort) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let effort = Some(effort.trim()).filter(|e| !e.is_empty());
        self.save_default(name, effort, project);
    }

    /// `/effort-default <level>`: the effort new sessions start at. On its own it says
    /// which that is.
    fn effort_default_command(&mut self, rest: &str) {
        match crate::config::Config::model_defaults(self.config_path.as_deref(), None) {
            Ok(defaults) => self.defaults = defaults,
            Err(e) => {
                self.note(Entry::Error(format!("could not read the default: {e:#}")));
                return;
            }
        }
        if rest.is_empty() {
            self.note(Entry::Info(format!(
                "default effort: {}. Usage: /effort-default <low|medium|high|xhigh>",
                self.defaults.1
            )));
            return;
        }
        if crate::client::Provider::of(&self.defaults.0) == crate::client::Provider::Ollama {
            self.note(Entry::Error(format!(
                "the default model, {}, is on Ollama, which takes no effort",
                self.defaults.0
            )));
            return;
        }
        if !crate::client::EFFORTS.contains(&rest) {
            self.note(Entry::Error(format!(
                "unknown effort {rest}; one of {}",
                crate::client::EFFORTS.join(", ")
            )));
            return;
        }
        let (model, effort) = (self.defaults.0.clone(), rest.to_string());
        self.save_default(&model, Some(&effort), false);
    }

    /// Write `model`, and `effort` where given, without switching this session.
    fn save_default(&mut self, model: &str, effort: Option<&str>, project: bool) {
        let path = if project {
            &self.project_config_path
        } else {
            &self.config_path
        };
        let Some(path) = path.clone() else {
            self.note(Entry::Error(
                "no config path to save the default in".to_string(),
            ));
            return;
        };
        let codex = crate::client::Provider::of(model) == crate::client::Provider::Codex;
        // Nothing on Ollama reads an effort, so picking one of its models leaves it be.
        let effort = effort.filter(|_| codex);
        if let Some(effort) = effort
            && !crate::client::EFFORTS.contains(&effort)
        {
            self.note(Entry::Error(format!(
                "unknown effort {effort}; one of {}",
                crate::client::EFFORTS.join(", ")
            )));
            return;
        }
        let mut keys = vec![("model", Some(model))];
        keys.extend(effort.map(|e| ("effort", Some(e))));
        let saved = match project {
            true => self
                .session
                .keep_trust(|| crate::config::save(&path, &keys)),
            false => crate::config::save(&path, &keys),
        };
        if let Err(e) = saved {
            self.note(Entry::Error(format!("could not save the default: {e:#}")));
            return;
        }
        self.defaults = match crate::config::Config::model_defaults(
            self.config_path.as_deref(),
            self.project_config_path.as_deref().filter(|_| project),
        ) {
            Ok(defaults) => defaults,
            Err(e) => {
                self.note(Entry::Error(format!(
                    "default saved, but could not read it back: {e:#}"
                )));
                return;
            }
        };
        let shown = match codex {
            true => format!("{} ({})", self.defaults.0, self.defaults.1),
            false => self.defaults.0.clone(),
        };
        let mut notice = format!(
            "default: {shown}, saved in {}. New sessions start on it; this one stays on {}.",
            path.display(),
            self.model
        );
        if !project
            && self
                .project_config_path
                .as_ref()
                .is_some_and(|path| path.exists())
        {
            notice.push_str(" Project config overrides global defaults where set.");
        }
        let set = |key: &str| std::env::var(key).is_ok_and(|v| !v.trim().is_empty());
        for key in ["BHAI_MODEL", "BHAI_EFFORT"].into_iter().filter(|k| set(k)) {
            notice.push_str(&format!(" {key} is set, and wins over the config."));
        }
        self.note(Entry::Info(notice));
    }

    /// The tokens a call on the compacted copy would read, while the prompt being typed
    /// asks to continue from it: the bar then describes the copy, not the history.
    pub fn forked(&self) -> Option<u64> {
        if self.inside.is_some() {
            return None;
        }
        crate::session::compact_then(self.input.value()).and(self.session.fork())
    }

    /// The goal `/goal` set, for the bar.
    pub fn goal(&self) -> Option<crate::goal::Goal> {
        self.session.goal()
    }

    /// The checklist `update_plan` set, for its panel.
    pub fn plan(&self) -> Option<crate::plan::Plan> {
        self.session.plan()
    }

    pub fn plan_top(&self, plan: &crate::plan::Plan, rows: usize) -> usize {
        let focus = plan
            .current()
            .or_else(|| plan.steps.iter().position(|s| !s.status.resolved()))
            .unwrap_or(plan.steps.len().saturating_sub(1));
        self.plan_scroll
            .unwrap_or_else(|| focus.saturating_sub(1))
            .min(plan.steps.len().saturating_sub(rows))
    }

    /// What the session is working on, as last said.
    pub fn title(&self) -> Option<String> {
        self.session.title()
    }

    /// The live observers, for their cards.
    pub fn monitors(&self) -> Vec<crate::monitor::View> {
        match self.attached() {
            Some(link) => link
                .monitors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|view| !matches!(view.state.as_str(), "done" | "stopped" | "failed"))
                .cloned()
                .collect(),
            None => self.session.monitors().active_views(),
        }
    }

    /// What the working row says the turn is doing.
    pub fn verb(&self) -> &'static str {
        self.session.verb().unwrap_or("working")
    }

    /// Tokens the next message would re-read now that the cache has likely lapsed.
    pub fn cold_tokens(&self) -> Option<u64> {
        self.session.cold_tokens()
    }

    /// Time the cached prefix has left, in its last minutes.
    pub fn cache_left(&self) -> Option<std::time::Duration> {
        self.session.cache_left()
    }

    /// Put the session on `model`, and say so.
    fn switch_model(&mut self, model: String, effort: String, window: Option<u64>) {
        let notice = match model == self.model {
            true => match crate::client::takes_effort_updates(&model) {
                true => format!(
                    "effort: {effort}. It goes in as an update before the next message, so the prompt cache stays."
                ),
                false => format!(
                    "effort: {effort}. This model caches per effort, and its cache had already gone cold, so nothing is lost."
                ),
            },
            false => model_notice(&model, &effort),
        };
        let switched = model != self.model;
        match self.session.set_model(model, effort, window) {
            Ok(()) => {
                // The loop takes the same window, so the status bar's ctx agrees with it.
                if switched {
                    self.limits.reported = window;
                }
                self.note(Entry::Info(notice))
            }
            Err(e) => self.note(Entry::Error(format!("cannot switch: {e}"))),
        }
    }

    /// `/clear`: the conversation goes, and with it everything the transcript's indexes
    /// stood for, so the view starts again at the bottom of an empty screen.
    fn clear(&mut self, cleanup: bool) {
        self.clear_pending = false;
        if let Err(e) = self.session.clear() {
            self.note(Entry::Error(e.to_string()));
            return;
        }
        if cleanup {
            crate::tools::bash::kill_all();
            self.session.monitors().clear();
            self.session.clear_queue();
            self.queued.clear();
            self.bg = None;
        }
        self.expanded.clear();
        self.drawn.clear_diagrams();
        self.diagrams.clear();
        self.pinned.clear();
        self.folds.clear();
        self.selection = None;
        self.hover = None;
        self.scroll = 0;
        self.follow = true;
    }

    /// `/queue` lists the prompts waiting behind the turn; `/queue clear` drops them.
    fn queue(&mut self, rest: &str) {
        if rest == "clear" {
            if self.session.clear_queue() == 0 {
                self.note(Entry::Info("queue: nothing waiting".to_string()));
            }
            self.queued.clear();
            return;
        }
        let queued = self.session.queued();
        self.queued = queued.clone();
        self.note(Entry::Info(queue_report(&queued)));
    }

    /// `/workflow <name> [input]`: the agent asks for confirmation before it launches
    /// anything, so this only hands the definition over.
    fn start_workflow(&mut self, rest: &str) {
        let (name, input) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if name.is_empty() {
            self.note(Entry::Info(workflow::report(&self.workflows)));
            return;
        }
        let started = workflow::find(&self.workflows.workflows, name)
            .map_err(|e| format!("{e:#}"))
            .and_then(|found| {
                self.session
                    .workflow(found, input.trim().to_string())
                    .map_err(|e| e.to_string())
            });
        match started {
            Ok(()) => self.working = true,
            Err(e) => self.note(Entry::Error(e)),
        }
    }

    /// `/usage`: ask the backend for the windows and the credits, and show them.
    fn usage(&mut self) {
        let session = Arc::clone(&self.session);
        tokio::spawn(async move {
            session.publish(match limits::fetch_now().await {
                Ok(body) => Event::Info(limits::report(&body, chrono::Local::now())),
                Err(e) => Event::Error(format!("could not read usage: {e:#}")),
            });
        });
    }

    /// `/mcp` shows the servers; `/mcp reload <name>` restarts one.
    fn mcp_command(&mut self, args: &str) {
        let mut words = args.split_whitespace();
        let (Some("reload"), Some(name), None) = (words.next(), words.next(), words.next()) else {
            match args.is_empty() {
                true => self.note(Entry::Info(crate::mcp::report(self.mcp.as_deref()))),
                false => self.note(Entry::Error("usage: /mcp [reload <server>]".to_string())),
            }
            return;
        };
        let Some(hub) = self.mcp.clone() else {
            self.note(Entry::Info(crate::mcp::report(None)));
            return;
        };
        let name = name.to_string();
        let session = Arc::clone(&self.session);
        tokio::spawn(async move {
            session.publish(match hub.reload(&name).await {
                Ok(line) => Event::Info(line),
                Err(e) => Event::Error(e),
            });
        });
    }

    /// Handle `/context` locally: export the breakdown and report where it went.
    fn export_context(&mut self) {
        self.follow = true;
        if self.session.privacy.active() {
            self.note(Entry::Error(
                "context export is unavailable in private mode".into(),
            ));
            return;
        }
        if let Some(link) = self.attached() {
            let get = (link.get)("/context".to_string());
            let session = Arc::clone(&self.session);
            tokio::spawn(async move {
                session.publish(match get.await {
                    Ok(profile) => Event::Info(remote_context(&profile)),
                    Err(e) => Event::Error(format!("context: {e}")),
                });
            });
            return;
        }
        let transcript = self.transcript();
        let cwd = std::env::current_dir().unwrap_or_default();
        let diagnostics = crate::sessions::debug_dir(&cwd, &self.session_id);
        let epoch = self.session.privacy.epoch();
        let session = Arc::clone(&self.session);
        tokio::spawn(async move {
            let event = match session.context().await {
                Some(mut profile) => {
                    profile.transcript = Some(transcript);
                    match session
                        .privacy
                        .public_at(epoch, || profile::export(&profile, &diagnostics))
                    {
                        Ok(path) => Event::Info(profile.summary(&path)),
                        Err(e) => Event::Error(format!("context export failed: {e:#}")),
                    }
                }
                None => Event::Error("the agent is not running".to_string()),
            };
            session.publish(event);
        });
    }

    /// Everything about this session in one file, for `/export-debug`. It goes in the
    /// working directory rather than under the session directory, since it is to be
    /// handed to someone: a path the user can see beats one they have to be told about.
    /// The profile is the one part that has to be asked for, so the rest is gathered
    /// here and the write waits on it.
    fn export_debug(&mut self) {
        self.follow = true;
        if self.session.privacy.active() {
            self.note(Entry::Error(
                "debug export is unavailable in private mode".into(),
            ));
            return;
        }
        let transcript = self.transcript();
        let session = Arc::clone(&self.session);
        let mut bundle = self.debug_bundle();
        let epoch = self.session.privacy.epoch();
        tokio::spawn(async move {
            bundle.profile = session.context().await.map(|mut profile| {
                profile.transcript = Some(transcript);
                profile
            });
            let dir = std::env::current_dir().unwrap_or_default();
            session.publish(
                match session
                    .privacy
                    .public_at(epoch, || debug::export(&bundle, &dir))
                {
                    Ok(path) => Event::Info(bundle.summary(&path)),
                    Err(e) => Event::Error(format!("debug export failed: {e:#}")),
                },
            );
        });
    }

    /// Open the session search, filtered by `query`, for a pick to put in the prompt.
    fn mention(&mut self, list: &[crate::sessions::Summary], query: &str) {
        let mut search = Search::sessions(
            Kind::Mention,
            list,
            &self.session_id,
            std::time::SystemTime::now(),
        );
        search.insert(query);
        self.search = Some(search);
    }

    /// Everything the export carries except the profile, which has to be asked for.
    fn debug_bundle(&self) -> debug::Bundle {
        let cwd = std::env::current_dir().unwrap_or_default();
        debug::Bundle {
            version: env!("CARGO_PKG_VERSION"),
            session_id: self.session_id.clone(),
            session_file: (!self.session_id.is_empty())
                .then(|| crate::sessions::path(&cwd.join(crate::sessions::DIR), &self.session_id)),
            home: std::env::var_os("HOME").map(PathBuf::from),
            branch: self.branch.name().map(str::to_string),
            terminal: ratatui::crossterm::terminal::size().ok(),
            backend: match self.model.starts_with("ollama:") {
                true => format!("ollama at {}", self.ollama_url),
                false => "codex".to_string(),
            },
            state: self.session.state(),
            wanted_mode: self.session.wanted_mode(),
            trusted: self.session.trusted(),
            limits: self.limits,
            permissions: self.session.permissions(),
            skills: skills_report(&self.skills),
            mcp: crate::mcp::report(self.mcp.as_deref()),
            workflows: workflow::report(&self.workflows),
            judged: debug::judge_log(
                &crate::sessions::debug_dir(&cwd, &self.session_id).join("judge.jsonl"),
            ),
            children: self.session.child_logs(),
            sidechains: (!self.session_id.is_empty())
                .then(|| cwd.join(crate::sessions::DIR).join(&self.session_id)),
            // The session's own transcript, not the child pane that may be open over it.
            entries: self.session.entries().list.clone(),
            profile: None,
            cwd,
        }
    }

    /// The badge numbers of every attributed entry, with the session totals.
    fn transcript(&self) -> Transcript {
        let state = self.session.state();
        Transcript {
            entries: state.entries,
            totals: Usage {
                input: state.input_tokens,
                cached: state.cached_tokens,
                cache_write: state.cache_write_tokens,
                output: state.output_tokens,
                reasoning: state.reasoning_tokens,
            },
            calls: state.calls,
        }
    }

    /// The transcript on screen: the open child's while inside one, the session's
    /// otherwise.
    pub fn entries(&self) -> MutexGuard<'_, Entries> {
        match &self.inside {
            Some(inside) => inside.entries.lock().unwrap_or_else(|e| e.into_inner()),
            None => self.session.entries(),
        }
    }

    /// The model, window and last input count of the pane on screen.
    pub fn status_context(&self) -> (String, u64, Option<u64>) {
        match &self.inside {
            Some(inside) => {
                let model = self
                    .children()
                    .into_iter()
                    .find(|row| row.id == inside.id)
                    .map(|row| row.model)
                    .unwrap_or_else(|| inside.model.clone());
                let window = crate::compact::Limits::default().window(&model);
                (
                    model,
                    window,
                    self.entries().last_usage.map(|usage| usage.input),
                )
            }
            None => (
                self.model.clone(),
                self.limits.window(&self.model),
                self.forked().or(self.last_usage.map(|usage| usage.input)),
            ),
        }
    }

    /// The child agents of the running turn, for the panel.
    pub fn children(&self) -> Vec<ChildRow> {
        self.session.children()
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// Open child `id`'s pane, or close the one already open on it. A child whose pane
    /// has gone (a new turn cleared it) leaves the transcript where it was.
    pub fn open_child(&mut self, id: &str) {
        if self.inside.as_ref().is_some_and(|open| open.id == id) {
            return self.leave_child();
        }
        let rows = self.children();
        let Some(row) = rows.iter().find(|row| row.id == id) else {
            return;
        };
        let Some(entries) = self.session.child_entries(id) else {
            return;
        };
        let visible = self.child_rows.len().max(1);
        let max = rows.len().saturating_sub(visible);
        let top = max.saturating_sub(self.children_scroll);
        if let Some(at) = rows.iter().position(|row| row.id == id) {
            if at < top {
                self.children_scroll = max.saturating_sub(at);
            } else if at >= top + visible {
                self.children_scroll = rows.len().saturating_sub(at + 1);
            }
        }
        self.inside = Some(Inside {
            id: row.id.clone(),
            model: row.model.clone(),
            identity: row.identity.clone(),
            description: row.description.clone(),
            entries,
        });
        self.enter_pane();
    }

    /// Step to the next child's pane, and out again past the last one.
    fn cycle_child(&mut self) {
        let rows = self.children();
        if rows.is_empty() {
            return;
        }
        let next = match &self.inside {
            None => Some(0),
            Some(open) => rows
                .iter()
                .position(|row| row.id == open.id)
                .map_or(Some(0), |at| Some(at + 1).filter(|at| *at < rows.len())),
        };
        match next.and_then(|at| rows.get(at)) {
            Some(row) => {
                let id = row.id.clone();
                self.inside = None;
                self.open_child(&id);
            }
            None => self.leave_child(),
        }
    }

    /// Whether a second ctrl+x now would stop the open child.
    pub fn stop_armed(&self) -> bool {
        self.stop_armed.as_ref().is_some_and(|(id, when)| {
            self.inside.as_ref().is_some_and(|open| &open.id == id) && when.elapsed() <= STOP_WINDOW
        })
    }

    /// Go back to the session's transcript.
    pub fn leave_child(&mut self) {
        self.inside = None;
        self.enter_pane();
    }

    /// A pane swap shows the foot of whatever is now on screen, with nothing selected
    /// from the pane that was.
    fn enter_pane(&mut self) {
        self.selection = None;
        self.expanded.clear();
        self.drawn.clear_diagrams();
        self.diagrams.clear();
        self.pinned.clear();
        self.follow = true;
        self.scroll = 0;
    }

    /// Show a notice that only this TUI produced.
    fn note(&self, entry: Entry) {
        self.session.entries().push(entry);
    }

    /// The entry a click would run the turn again on: the failure the last turn ended
    /// on, and only while nothing is running and nothing has been said since.
    fn retryable(&self) -> Option<usize> {
        if self.working || self.inside.is_some() {
            return None;
        }
        let entries = self.entries();
        let last = entries.list.len().checked_sub(1)?;
        matches!(entries.list.get(last), Some(Entry::Failed(_))).then_some(last)
    }

    /// Run the failed turn again, on the history the agent still holds.
    fn retry(&mut self) {
        self.follow = true;
        if let Err(e) = self.session.retry() {
            self.note(Entry::Error(e.to_string()));
        }
    }

    /// Answer the trust question. Yes records the project and lets it into the mode the
    /// config asked for; no leaves it in `ask`, and `/trust` can still change that later.
    fn answer_trust(&mut self, trust: bool) {
        let Some(gate) = self.trust_gate.take() else {
            return;
        };
        if !trust {
            self.note(Entry::Info(format!(
                "not trusted: {} stays in ask mode. /trust when you have looked at it.",
                gate.root
            )));
            return;
        }
        match self.session.trust() {
            // `Event::Mode` follows and sets the mode; this only says what happened.
            Ok(text) => self.note(Entry::Info(text)),
            Err(e) => self.note(Entry::Error(format!("{e:#}"))),
        }
    }

    /// Keys while an approval is up. The answers that allow something wait until the
    /// command's end has been on screen and `APPROVAL_SETTLE` has passed since the box
    /// reached the screen, so a steer being typed does not approve; `a` and `p` save a
    /// permanent rule, so a typed one asks for a second press, which counts only once the
    /// frame asking for it has settled the same way: a steer word like "apply" would
    /// otherwise arm and confirm in one batch of keys. A click skips the second
    /// press but not the wait: the second click of a double click lands on the next
    /// approval when one comes up in the same place.
    fn approval_key(&mut self, code: KeyCode, ctrl: bool, clicked: bool) {
        let page = self.approval_page.max(1);
        let allows = matches!(code, KeyCode::Char('y' | 'a' | 'p')) && !ctrl;
        let settled = match (&self.pending, self.approval_shown) {
            (Some(p), Some((id, Some(at)))) => p.id == id && at.elapsed() >= APPROVAL_SETTLE,
            _ => false,
        };
        // Approving what has not been read is how a hidden tail gets through.
        if allows && (!self.approval_seen || !settled) {
            return;
        }
        let armed = self.armed.take();
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.scroll_approval(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_approval(1),
            KeyCode::PageUp => self.scroll_approval(-(page as isize)),
            KeyCode::PageDown => self.scroll_approval(page as isize),
            KeyCode::Home => self.approval_scroll = 0,
            KeyCode::End => self.approval_scroll = usize::MAX,
            KeyCode::Char('y') if !ctrl => self.answer(Answer::Accept(None)),
            KeyCode::Char(c @ ('a' | 'p')) if !ctrl => {
                let remember = if c == 'a' {
                    Remember::Exact
                } else {
                    Remember::Prefix
                };
                let confirms = matches!(armed, Some((k, Some(at))) if k == c && at.elapsed() >= APPROVAL_SETTLE);
                if clicked || confirms {
                    self.answer(Answer::Accept(Some(remember)));
                } else if self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.offers.get(remember).is_some())
                {
                    self.armed = Some((c, None));
                }
            }
            KeyCode::Char('r' | 'n') | KeyCode::Esc => self.answer(Answer::Reject),
            KeyCode::Char('c') if ctrl => self.interrupt(),
            _ => {}
        }
    }

    fn scroll_approval(&mut self, by: isize) {
        self.approval_scroll = self.approval_scroll.saturating_add_signed(by);
    }

    /// A new approval starts at the top, and nothing of it has been read yet.
    fn reset_approval_view(&mut self) {
        self.approval_scroll = 0;
        self.approval_seen = false;
    }

    /// A remember key does nothing unless the prompt offers that rule.
    fn answer(&mut self, answer: Answer) {
        let Some(pending) = &self.pending else {
            return;
        };
        if answer
            .remember()
            .is_some_and(|r| pending.offers.get(r).is_none())
        {
            return;
        }
        let id = pending.id;
        self.pending = None;
        self.session.answer(answer, Some(id));
    }

    /// Put sudo's question to the user, after any already waiting.
    pub fn ask_password(&mut self, request: askpass::Request) {
        self.passwords.push_back(request);
    }

    /// Send what was typed to the front question's sudo, or refuse it.
    fn answer_password(&mut self, give: bool) {
        let typed = std::mem::take(&mut self.typed);
        if let Some(request) = self.passwords.pop_front() {
            let _ = request.reply.send(give.then_some(typed));
        }
    }

    fn interrupt(&mut self) {
        self.pending = None;
        self.session.interrupt();
    }

    /// Whether there is anything to stop: a turn, or a child still running after the
    /// turn that started it has ended.
    /// Quit on the second call within `QUIT_WINDOW`; the first only says so.
    fn minimise(&mut self) {
        if self.attached().is_some() {
            self.quit = true;
        } else if !self.native_terminal {
            self.note(Entry::Error("this terminal is not managed; start a new interactive bhai session to use /minimise".into()));
        } else if self.session.privacy.active() {
            self.note(Entry::Error(
                "private sessions are not discoverable; leave private mode before minimising"
                    .into(),
            ));
        } else {
            self.minimising = true;
        }
    }

    fn confirm_quit(&mut self) {
        let now = Instant::now();
        match self.quit_armed {
            Some(at) if now.duration_since(at) <= QUIT_WINDOW => self.quit = true,
            _ => {
                self.quit_armed = Some(now);
                self.follow = true;
                let said = match self.attached() {
                    Some(_) => "press again to detach; the session keeps running there",
                    None => "press again to quit",
                };
                self.note(Entry::Info(said.to_string()));
            }
        }
    }

    /// Restore an unanswered prompt; otherwise interrupt the parent turn.
    fn interrupt_turn(&mut self) {
        if self.input.is_empty() && self.session.edit_prompt() {
            return;
        }
        self.session.interrupt_turn();
    }

    /// The link to where the session this one shows is served, when it is attached.
    pub fn attached(&self) -> Option<&crate::session::Link> {
        self.session.link().map(|link| &**link)
    }

    fn busy(&self) -> bool {
        self.working || self.session.child_running() || self.session.shell_running()
    }

    fn scroll_by(&mut self, delta: isize) {
        let target = self.scroll as isize + delta;
        self.scroll = target.clamp(0, self.max_scroll as isize) as usize;
        self.follow = self.scroll >= self.max_scroll;
    }
}
/// What `/as` prints. The identity is fixed for the session, so switching needs a new one.
fn switch_notice(current: &str, name: &str) -> String {
    if name.is_empty() {
        return format!("identity: {current}. Usage: /as <name>");
    }
    format!(
        "identity: {current}. The identity is fixed for the session; to switch, quit and run: bhai --as {name}"
    )
}

/// What a switch prints. A model that takes no effort is not said to run at one, since
/// nothing on that backend is sent it.
fn model_notice(model: &str, effort: &str) -> String {
    let provider = crate::client::Provider::of(model);
    match provider {
        crate::client::Provider::Codex => {
            format!(
                "model: {model} ({effort} effort) on codex. The switch starts the prompt cache again, and the thinking of the model before it is dropped: it cannot be replayed to another one."
            )
        }
        crate::client::Provider::Ollama => {
            format!(
                "model: {model} on ollama, served locally. It takes no reasoning effort, so none is sent."
            )
        }
    }
}

/// What `/mouse` prints. Capture is what turns the wheel into scroll events and drags
/// into transcript selection, so turning it off hands both back to the terminal.
fn mouse_notice(on: bool) -> String {
    match on {
        true => "mouse: on. Drag selects, ctrl+y copies, the wheel scrolls.".to_string(),
        false => {
            "mouse: off. Select and copy with the terminal's own mouse; /mouse turns it back on."
                .to_string()
        }
    }
}

/// What `/queue` prints: each waiting prompt in the order it will run.
fn queue_report(queued: &[String]) -> String {
    if queued.is_empty() {
        return "queue: nothing waiting. /queue clear drops what is.".to_string();
    }
    let mut out = format!("queue: {} waiting", queued.len());
    for (i, text) in queued.iter().enumerate() {
        let line = text.trim().lines().next().unwrap_or_default();
        out.push_str(&format!("\n{:>3}. {}", i + 1, line));
    }
    out
}

/// What `/skills` prints: each skill, where it came from and its listing cost.
fn skills_report(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return "skills: none loaded".to_string();
    }
    let total: usize = skills.iter().map(|s| s.entry().len() + 1).sum();
    let mut out = format!(
        "skills: {} listed, about {} tokens",
        skills.len(),
        total.div_ceil(4)
    );
    for skill in skills {
        let tokens = (skill.entry().len() + 1).div_ceil(4);
        out.push_str(&format!(
            "\n{:>5} tok  {}  ({})",
            tokens, skill.name, skill.source
        ));
    }
    out
}

/// Mouse input while the diff pane is open. Returns whether the screen needs a redraw.
fn diff_mouse(diff: &mut DiffView, mouse: MouseEvent) -> bool {
    match mouse.kind {
        MouseEventKind::ScrollUp => diff.scroll_by(-(WHEEL_LINES as isize)),
        MouseEventKind::ScrollDown => diff.scroll_by(WHEEL_LINES as isize),
        MouseEventKind::Down(MouseButton::Left) => diff.click(mouse.column, mouse.row),
        _ => return false,
    }
    true
}

/// tui-input's crossterm mapping covers readline keys and `ctrl+arrow`, but it matches
/// the modifiers exactly, so it has nothing for the escape sequences macOS terminals
/// send for `option+arrow` and `cmd+arrow`, nor for a cursor key held with shift. Those
/// are mapped here first; everything else falls through to tui-input.
fn input_request(key: KeyEvent) -> Option<InputRequest> {
    let alt =
        key.modifiers.contains(KeyModifiers::ALT) || key.modifiers.contains(KeyModifiers::META);
    let cmd = key.modifiers.contains(KeyModifiers::SUPER);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    let mapped = match key.code {
        // option+arrow: `\e[1;3D` in most terminals, `\eb` when option is sent as meta.
        KeyCode::Left if alt => Some(InputRequest::GoToPrevWord),
        KeyCode::Right if alt => Some(InputRequest::GoToNextWord),
        KeyCode::Char('b') if alt => Some(InputRequest::GoToPrevWord),
        KeyCode::Char('f') if alt => Some(InputRequest::GoToNextWord),
        // cmd+arrow jumps to the ends of the line, cmd+backspace clears it.
        KeyCode::Left if cmd => Some(InputRequest::GoToStart),
        KeyCode::Right if cmd => Some(InputRequest::GoToEnd),
        KeyCode::Backspace if cmd => Some(InputRequest::DeleteLine),
        // shift+cursor key: the same move, with the caller extending the selection.
        KeyCode::Left if shift => Some(InputRequest::GoToPrevChar),
        KeyCode::Right if shift => Some(InputRequest::GoToNextChar),
        KeyCode::Home if shift => Some(InputRequest::GoToStart),
        KeyCode::End if shift => Some(InputRequest::GoToEnd),
        _ => None,
    };
    mapped.or_else(|| to_input_request(&TermEvent::Key(key)))
}

#[cfg(test)]
impl App {
    /// An app on a session with no agent behind it.
    pub fn detached() -> Self {
        let (tx_user, _) = tokio::sync::mpsc::channel(1);
        let (tx_control, _) = tokio::sync::mpsc::channel(1);
        App::new(Session::new(
            "m".to_string(),
            "medium".to_string(),
            "general".to_string(),
            tx_user,
            tx_control,
            Arc::default(),
            Arc::default(),
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rc_pairing_takes_keys_paste_and_mouse_before_prompt_or_approval() {
        for approval in [false, true] {
            for close in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('c')] {
                let (mut app, mut user, mut control) = connected();
                assert!(app.rc_pairing.is_none());
                app.input.set("unsent draft".to_string());
                if approval {
                    app.pending = Some(Approval {
                        id: 7,
                        tool: "bash".to_string(),
                        command: "ls".to_string(),
                        preview: None,
                        offers: Default::default(),
                        risk: Default::default(),
                    });
                }
                let entries = app.entries().list.len();
                app.rc_pairing = Some(vec!["private QR".to_string()]);
                app.on_key(key(KeyCode::Char('l'), KeyModifiers::NONE));
                assert!(app.rc_pairing_large);
                app.on_key(key(KeyCode::Char('L'), KeyModifiers::SHIFT));
                assert!(!app.rc_pairing_large);
                for code in [KeyCode::Char('y'), KeyCode::Char('n'), KeyCode::Tab] {
                    app.on_key(key(code, KeyModifiers::NONE));
                }
                app.on_paste("ignored paste");
                assert!(!app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 0, 0)));
                app.on_key(key(
                    close,
                    if close == KeyCode::Char('c') {
                        KeyModifiers::CONTROL
                    } else {
                        KeyModifiers::NONE
                    },
                ));
                assert!(app.rc_pairing.is_none());
                assert_eq!(app.input.value(), "unsent draft");
                assert_eq!(app.pending.is_some(), approval);
                assert_eq!(app.entries().list.len(), entries);
                assert!(!app.quit);
                assert!(user.try_recv().is_err());
                assert!(control.try_recv().is_err());
            }
        }
    }

    #[test]
    fn minimise_keeps_running_turn_and_never_sends_an_interrupt() {
        for working in [false, true] {
            let (mut app, mut user, mut control) = connected();
            app.native_terminal = true;
            app.working = working;
            app.input.set("/minimise".into());
            app.submit();
            assert!(app.minimising);
            assert!(!app.quit);
            assert_eq!(app.working, working);
            assert!(user.try_recv().is_err());
            assert!(control.try_recv().is_err());
        }
    }

    #[test]
    fn f3_minimises_with_an_approval_waiting_without_answering_it() {
        let (mut app, mut user, mut control) = connected();
        app.native_terminal = true;
        app.working = true;
        app.pending = Some(Approval {
            id: 7,
            tool: "bash".into(),
            command: "cargo test".into(),
            preview: None,
            offers: Default::default(),
            risk: Default::default(),
        });
        app.input.set("unsent draft".into());
        app.on_key(key(KeyCode::F(3), KeyModifiers::NONE));
        assert!(app.minimising && !app.quit);
        assert_eq!(app.input.value(), "unsent draft");
        assert_eq!(app.pending.as_ref().unwrap().id, 7);
        assert!(app.working);
        assert!(user.try_recv().is_err());
        assert!(control.try_recv().is_err());
    }

    #[test]
    fn minimise_refuses_unmanaged_and_private_sessions() {
        let (mut app, mut user, mut control) = connected();
        app.input.set("/minimise".into());
        app.submit();
        assert!(!app.minimising && !app.quit);
        app.native_terminal = true;
        app.session.privacy.begin();
        app.input.set("/minimise".into());
        app.submit();
        assert!(!app.minimising && !app.quit);
        assert!(user.try_recv().is_err());
        assert!(control.try_recv().is_err());
    }

    #[test]
    fn runtime_remote_control_is_explicit_and_never_becomes_a_prompt() {
        let (mut app, mut user, mut control) = connected();
        app.working = true;
        app.input.set("/remote-control".into());
        app.submit();
        assert!(app.rc_request.is_none());
        app.rc_relay = Some("https://relay.example.com".into());
        app.input.set("/remote-control".into());
        app.submit();
        assert!(
            matches!(app.rc_request.take(), Some(crate::relay::Change::Enable(url)) if url == "https://relay.example.com")
        );
        app.input
            .set("/remote-control http://untrusted.example.com".into());
        app.submit();
        assert!(app.rc_request.is_none());
        app.input.set("/remote-control off".into());
        app.submit();
        assert!(matches!(
            app.rc_request.take(),
            Some(crate::relay::Change::Disable)
        ));
        assert!(app.working);
        assert!(!app.quit);
        assert!(user.try_recv().is_err());
        assert!(control.try_recv().is_err());
    }

    #[test]
    fn rc_without_a_relay_never_starts_a_model_turn() {
        let (mut app, mut user, mut control) = connected();
        app.input.set("/rc".to_string());
        app.submit();
        assert!(app.rc_pairing.is_none());
        assert!(app.rc_relay.is_none());
        assert!(app.entries().list.iter().any(
            |entry| matches!(entry, Entry::Error(message) if message.contains("--rc ADDRESS"))
        ));
        assert!(user.try_recv().is_err());
        assert!(control.try_recv().is_err());
    }

    #[test]
    fn name_commands_update_the_session_without_starting_a_turn() {
        let mut app = App::detached();
        for command in ["/name review", "/rename release candidate", "/name"] {
            app.input.set(command.to_string());
            app.submit();
            assert!(app.input.is_empty());
            assert!(!app.session.state().working);
        }
        assert_eq!(app.session.name().as_deref(), Some("release candidate"));
    }

    /// Attached, ctrl+c twice detaches mid-turn and never sends the interrupt, while esc
    /// stops the turn there with one press.
    #[test]
    fn attached_ctrl_c_detaches_without_interrupting() {
        let app = App::detached();
        let (tx, mut actions) = tokio::sync::mpsc::unbounded_channel();
        app.session.attach(Arc::new(crate::session::Link::new(
            "http://127.0.0.1:7878".to_string(),
            tx,
            Box::new(|_| Box::pin(async { Err("offline".to_string()) })),
        )));
        let mut app = app;
        app.session.mirror(Event::User("go".to_string()));
        app.on_event(Event::User("go".to_string()));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.on_key(ctrl_c);
        assert!(!app.quit);
        app.on_key(ctrl_c);
        assert!(app.quit);
        assert!(actions.try_recv().is_err());
        app.quit = false;
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(
            actions.try_recv(),
            Ok(crate::session::Action::InterruptTurn)
        );
        assert!(actions.try_recv().is_err());
    }

    #[test]
    fn shell_prefixes_route_to_shell_without_sending_a_model_prompt() {
        let (mut app, mut user, _) = connected();
        app.session.privacy.begin();
        app.session.privacy.finish(true);
        let mut events = app.session.subscribe();
        for prefix in ['!', '$'] {
            app.input.set(format!("{prefix}echo hi"));
            app.submit();
            assert!(matches!(
                events.try_recv().unwrap(),
                crate::session::Event::Error(text) if text.contains("unavailable in private mode")
            ));
            assert!(user.try_recv().is_err());
        }
    }

    #[test]
    fn attached_only_the_commands_that_reach_the_session_are_taken() {
        let served = [Skill {
            name: "served-skill".to_string(),
            description: String::new(),
            dir: Default::default(),
            source: String::new(),
        }];
        for allowed in [
            "hi",
            "/model gpt-5.5",
            "/context",
            "/btw why",
            "/queue",
            "/permissions",
            "/skills",
            "/allow Bash(ls)",
            "/served-skill go",
        ] {
            assert_eq!(refused_attached(allowed, &served), None, "{allowed}");
        }
        for (refused, name) in [
            ("!ls", "!"),
            ("$ls", "$"),
            ("/diff", "/diff"),
            ("/clear", "/clear"),
            ("/queue clear", "/queue"),
            ("/permissions recover", "/permissions"),
            ("/model-default-global x", "/model-default-global"),
            ("/some-skill go", "/some-skill"),
        ] {
            assert_eq!(
                refused_attached(refused, &served).as_deref(),
                Some(name),
                "{refused}"
            );
        }
    }

    /// An app whose session still has an agent listening, so a switch reaches it. The
    /// receivers come back with it: dropped, the channels close and nothing is accepted.
    type Listening = (
        App,
        tokio::sync::mpsc::Receiver<crate::agent::UserInput>,
        tokio::sync::mpsc::Receiver<crate::agent::Control>,
    );

    fn connected() -> Listening {
        let (tx_user, user) = tokio::sync::mpsc::channel(4);
        let (tx_control, control) = tokio::sync::mpsc::channel(4);
        let app = App::new(Session::new(
            "gpt-5.5".to_string(),
            "medium".to_string(),
            "general".to_string(),
            tx_user,
            tx_control,
            Arc::default(),
            Arc::default(),
            None,
        ));
        (app, user, control)
    }

    fn moved(row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: 0,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn hover_redraws_only_when_the_entry_changes() {
        let mut app = App::detached();
        app.rows = vec![(1..3, 0), (4..5, 1)];
        assert!(app.on_mouse(moved(1)));
        assert_eq!(app.hover, Some(0));
        assert!(!app.on_mouse(moved(2)), "same entry");
        assert!(app.on_mouse(moved(3)), "the blank line between entries");
        assert_eq!(app.hover, None);
        assert!(!app.on_mouse(moved(0)));
        assert!(app.on_mouse(moved(4)));
        assert_eq!(app.hover, Some(1));

        // The entry acts on the release, so a drag can select instead of clicking.
        let click = |app: &mut App| {
            app.on_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                ..moved(4)
            });
            app.on_mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                ..moved(4)
            })
        };
        assert!(click(&mut app));
        assert!(app.pinned.contains(&1));
        assert!(click(&mut app));
        assert!(app.pinned.is_empty());
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            ..moved(4)
        };
        assert!(app.on_mouse(wheel), "the wheel still scrolls");
    }

    #[test]
    fn clicking_the_failure_the_turn_ended_on_runs_it_again() {
        let (mut app, _user, mut control) = connected();
        app.session()
            .publish(Event::TurnFailed("request failed".to_string()));
        app.on_event(Event::TurnEnd);
        let last = app.entries().list.len() - 1;
        assert!(matches!(
            app.entries().list.last(),
            Some(Entry::Failed(t)) if t == "request failed"
        ));
        app.rows = vec![(0..1, 0), (2..3, last)];

        let click = |app: &mut App, row: u16| {
            app.on_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                ..moved(row)
            }) | app.on_mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                ..moved(row)
            })
        };
        assert!(click(&mut app, 2));
        assert!(
            matches!(control.try_recv(), Ok(crate::agent::Control::Retry)),
            "the click did not ask for a retry"
        );
        // Not a pin: the click ran the turn rather than marking the entry.
        assert!(app.pinned.is_empty());

        // While that turn runs there is nothing to run again, so the click pins as usual.
        assert!(click(&mut app, 2));
        assert!(app.pinned.contains(&last));
        assert!(control.try_recv().is_err(), "a second retry went out");
    }

    #[test]
    fn only_the_last_entry_is_the_one_a_click_runs_again() {
        let mut app = App::detached();
        app.session()
            .publish(Event::TurnFailed("request failed".to_string()));
        app.on_event(Event::TurnEnd);
        let failed = app.entries().list.len() - 1;
        assert_eq!(app.retryable(), Some(failed));
        // Anything said since has moved the history on.
        app.entries().push(Entry::User("never mind".to_string()));
        assert_eq!(app.retryable(), None);
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn ctrl_o_walks_the_subagents_and_the_prompt_types_into_the_open_one() {
        let mut app = App::detached();
        let started = |id: &str| Event::ChildStarted {
            id: id.to_string(),
            identity: "worker".to_string(),
            model: "gpt-5.5".to_string(),
            description: "read the docs".to_string(),
            task: "go".to_string(),
        };
        app.session().publish(started("a1"));
        app.session().publish(started("b2"));
        let (_mailbox, mut posted) = crate::agent::Mailbox::open(&app.session().mailboxes(), "b2");

        let ctrl_o = || key(KeyCode::Char('o'), KeyModifiers::CONTROL);
        app.on_key(ctrl_o());
        assert_eq!(app.inside.as_ref().map(|i| i.id.as_str()), Some("a1"));
        app.on_key(ctrl_o());
        assert_eq!(app.inside.as_ref().map(|i| i.id.as_str()), Some("b2"));

        // A prompt typed inside goes to that child, not to the session.
        app.input.set("look at the tests too".to_string());
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(posted.try_recv().unwrap(), "look at the tests too");
        assert!(
            app.session().entries().list.len() == 1,
            "the session's transcript keeps only its opening notice"
        );
        assert!(matches!(
            app.entries().list.last(),
            Some(Entry::User(t)) if t == "look at the tests too"
        ));

        // Past the last one it comes back out, and so does esc.
        app.on_key(ctrl_o());
        assert!(app.inside.is_none());
        app.on_key(ctrl_o());
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.inside.is_none());
    }

    #[test]
    fn ctrl_x_inside_a_pane_stops_that_child_only() {
        let cancel = Arc::new(crate::agent::Cancel::default());
        let (tx_user, _) = tokio::sync::mpsc::channel(1);
        let (tx_control, _) = tokio::sync::mpsc::channel(1);
        let mut app = App::new(Session::new(
            "m".to_string(),
            "medium".to_string(),
            "general".to_string(),
            tx_user,
            tx_control,
            Arc::clone(&cancel),
            Arc::default(),
            None,
        ));
        for id in ["a1", "b2"] {
            app.session().publish(Event::ChildStarted {
                id: id.to_string(),
                identity: "worker".to_string(),
                model: "gpt-5.5".to_string(),
                description: "read the docs".to_string(),
                task: "go".to_string(),
            });
        }
        let (a, b) = (cancel.child("a1"), cancel.child("b2"));
        let ctrl_x = || key(KeyCode::Char('x'), KeyModifiers::CONTROL);

        // Outside a pane the key means nothing.
        app.on_key(ctrl_x());
        assert!(!a.load(std::sync::atomic::Ordering::Relaxed));

        app.open_child("a1");
        app.on_key(ctrl_x());
        assert!(app.stop_armed(), "the first press only asks");
        assert!(!a.load(std::sync::atomic::Ordering::Relaxed));
        app.on_key(ctrl_x());
        assert!(a.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!b.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!app.stop_armed());

        drop(a);
        app.on_key(ctrl_x());
        app.on_key(ctrl_x());
        assert!(matches!(
            app.entries().list.last(),
            Some(Entry::Error(t)) if t == "that subagent has finished"
        ));
    }

    #[test]
    fn a_pending_ctrl_x_lapses_with_another_key_or_time() {
        let cancel = Arc::new(crate::agent::Cancel::default());
        let (tx_user, _) = tokio::sync::mpsc::channel(1);
        let (tx_control, _) = tokio::sync::mpsc::channel(1);
        let mut app = App::new(Session::new(
            "m".to_string(),
            "medium".to_string(),
            "general".to_string(),
            tx_user,
            tx_control,
            Arc::clone(&cancel),
            Arc::default(),
            None,
        ));
        app.session().publish(Event::ChildStarted {
            id: "a1".to_string(),
            identity: "worker".to_string(),
            model: "gpt-5.5".to_string(),
            description: "read the docs".to_string(),
            task: "go".to_string(),
        });
        let a = cancel.child("a1");
        let ctrl_x = || key(KeyCode::Char('x'), KeyModifiers::CONTROL);
        app.open_child("a1");

        app.on_key(ctrl_x());
        app.on_key(key(KeyCode::Char('k'), KeyModifiers::NONE));
        assert!(!app.stop_armed(), "another key disarms");
        app.on_key(ctrl_x());
        assert!(!a.load(std::sync::atomic::Ordering::Relaxed));

        app.stop_armed = Some(("a1".to_string(), Instant::now() - STOP_WINDOW * 2));
        assert!(!app.stop_armed());
        app.on_key(ctrl_x());
        assert!(
            !a.load(std::sync::atomic::Ordering::Relaxed),
            "too late to confirm"
        );
        assert!(app.stop_armed(), "it asks again");
        app.on_key(ctrl_x());
        assert!(a.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn attached_ctrl_x_asks_before_it_sends_the_stop() {
        let mut app = App::detached();
        let (tx, mut actions) = tokio::sync::mpsc::unbounded_channel();
        app.session.attach(Arc::new(crate::session::Link::new(
            "http://127.0.0.1:7878".to_string(),
            tx,
            Box::new(|_| Box::pin(async { Err("offline".to_string()) })),
        )));
        app.session.mirror(Event::ChildStarted {
            id: "a1".to_string(),
            identity: "worker".to_string(),
            model: "gpt-5.5".to_string(),
            description: "read the docs".to_string(),
            task: "go".to_string(),
        });
        app.open_child("a1");
        let ctrl_x = || key(KeyCode::Char('x'), KeyModifiers::CONTROL);

        app.on_key(ctrl_x());
        assert!(app.stop_armed());
        assert!(actions.try_recv().is_err(), "the first press sends nothing");
        app.on_key(ctrl_x());
        assert_eq!(
            actions.try_recv(),
            Ok(crate::session::Action::InterruptChild("a1".to_string()))
        );
    }

    #[test]
    fn a_prompt_for_a_subagent_that_has_ended_says_so() {
        let mut app = App::detached();
        app.session().publish(Event::ChildStarted {
            id: "a1".to_string(),
            identity: "worker".to_string(),
            model: "gpt-5.5".to_string(),
            description: "read the docs".to_string(),
            task: "go".to_string(),
        });
        app.open_child("a1");
        app.input.set("anything".to_string());
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            app.entries().list.last(),
            Some(Entry::Error(t)) if t.contains("that subagent has finished")
        ));
    }

    #[test]
    fn option_arrows_jump_by_word() {
        for (code, want) in [
            (KeyCode::Left, InputRequest::GoToPrevWord),
            (KeyCode::Right, InputRequest::GoToNextWord),
        ] {
            assert_eq!(input_request(key(code, KeyModifiers::ALT)), Some(want));
            assert_eq!(input_request(key(code, KeyModifiers::META)), Some(want));
        }
        // The `option as meta` form terminals send instead of an arrow sequence.
        assert_eq!(
            input_request(key(KeyCode::Char('b'), KeyModifiers::ALT)),
            Some(InputRequest::GoToPrevWord)
        );
    }

    #[test]
    fn plain_arrows_move_one_character() {
        assert_eq!(
            input_request(key(KeyCode::Left, KeyModifiers::NONE)),
            Some(InputRequest::GoToPrevChar)
        );
    }

    #[test]
    fn shift_maps_the_cursor_keys_tui_input_skips() {
        for (code, want) in [
            (KeyCode::Left, InputRequest::GoToPrevChar),
            (KeyCode::Right, InputRequest::GoToNextChar),
            (KeyCode::Home, InputRequest::GoToStart),
            (KeyCode::End, InputRequest::GoToEnd),
        ] {
            assert_eq!(input_request(key(code, KeyModifiers::SHIFT)), Some(want));
        }
    }

    #[test]
    fn readline_keys_still_work() {
        assert_eq!(
            input_request(key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
            Some(InputRequest::GoToStart)
        );
        assert_eq!(
            input_request(key(KeyCode::Char('w'), KeyModifiers::CONTROL)),
            Some(InputRequest::DeletePrevWord)
        );
        assert_eq!(
            input_request(key(KeyCode::Left, KeyModifiers::CONTROL)),
            Some(InputRequest::GoToPrevWord)
        );
    }

    #[test]
    fn model_notice_names_the_backend() {
        let local = model_notice("ollama:gemma4:e2b", "medium");
        assert!(local.starts_with("model: ollama:gemma4:e2b on ollama, served locally"));
        assert!(
            !local.contains("medium"),
            "no effort reaches Ollama, so none is claimed: {local}"
        );
        assert!(
            model_notice("gpt-5.5", "high").starts_with("model: gpt-5.5 (high effort) on codex.")
        );
    }

    #[test]
    fn clear_drops_the_conversation_and_what_the_view_held_of_it() {
        let (mut app, _user, mut control) = connected();
        app.entries().push(Entry::Output("old output".to_string()));
        app.expanded.insert(1);
        app.pinned.insert(1);
        app.scroll = 7;
        app.follow = false;

        app.input.set("/clear".to_string());
        app.submit();
        assert!(app.clear_pending);
        assert!(control.try_recv().is_err());
        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(!app.clear_pending);
        assert!(matches!(
            control.try_recv(),
            Ok(crate::agent::Control::Clear)
        ));
        assert!(app.expanded.is_empty() && app.pinned.is_empty());
        assert_eq!(app.scroll, 0);
        assert!(app.follow);
        // The agent answers once the history is gone, and the transcript goes with it.
        app.session.publish(Event::Cleared);
        let entries = app.entries();
        assert!(
            matches!(entries.list.as_slice(), [Entry::Info(t)] if t == "conversation cleared"),
            "{:?}",
            entries.list
        );
    }

    #[test]
    fn clear_can_be_cancelled_without_dropping_the_conversation() {
        let (mut app, _user, mut control) = connected();
        app.input.set("/clear".into());
        app.submit();
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.clear_pending);
        assert!(control.try_recv().is_err());
        assert!(!app.entries().list.is_empty());
    }

    #[tokio::test]
    async fn clear_clean_slate_removes_monitors_and_queued_prompts() {
        const CHILD: &str = "BHAI_TEST_CLEAR_CLEAN_SLATE";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "app::tests::clear_clean_slate_removes_monitors_and_queued_prompts",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use crate::tools::Tool;
        let args = serde_json::json!({"command": "sleep 60", "yield_time_ms": 250});
        let (output, ok) = crate::tools::bash::Bash.execute(&args).await;
        assert!(ok, "{output}");
        let group = crate::tools::bash::kept()[0].group.unwrap();
        let (mut app, _user, mut control) = connected();
        let monitors = app.session.monitors();
        monitors
            .add(crate::monitor::Spec {
                name: "test".into(),
                command: "printf '{}'".into(),
                workdir: std::env::temp_dir(),
                interval_secs: 2,
                timeout_secs: 1,
                hooks: vec![],
            })
            .unwrap();
        app.input.set("/clear".into());
        app.submit();
        assert_eq!(monitors.views().len(), 1);
        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(monitors.views().len(), 1);
        assert!(!crate::tools::bash::kept().is_empty());
        assert!(matches!(
            control.try_recv(),
            Ok(crate::agent::Control::Clear)
        ));
        app.input.set("/clear".into());
        app.submit();
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(crate::tools::bash::kept().is_empty());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let output = tokio::process::Command::new("/bin/ps")
                    .args(["-o", "stat=", "-p", &group.to_string()])
                    .output()
                    .await
                    .unwrap();
                let state = String::from_utf8_lossy(&output.stdout);
                if state.trim().is_empty() || state.trim().starts_with('Z') {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(!app.clear_pending);
        assert!(monitors.views().is_empty());
        assert!(app.session.queued().is_empty());
        assert!(matches!(
            control.try_recv(),
            Ok(crate::agent::Control::Clear)
        ));
    }

    /// `auto` mode never prompts, so a call it denies has no approval to answer. The
    /// rule is the way to permit one from the prompt, and the deny text names it.
    #[test]
    fn allow_adds_a_rule_from_the_prompt_and_bare_allow_says_how() {
        let (mut app, _user, _control) = connected();
        let last = |app: &mut App| match app.entries().list.last() {
            Some(Entry::Info(text) | Entry::Error(text)) => text.clone(),
            other => panic!("{other:?}"),
        };

        app.input.set("/allow".to_string());
        app.submit();
        assert!(last(&mut app).starts_with("/allow <rule>"));

        app.input.set("/allow Bash(brew install:*)".to_string());
        app.submit();
        assert!(last(&mut app).starts_with("allowed Bash(brew install:*)"));
        assert!(app.session.permissions().contains("Bash(brew install:*)"));

        app.input.set("/allow not a rule".to_string());
        app.submit();
        assert!(last(&mut app).contains("expected a tool name"));
    }

    #[test]
    fn plan_inspection_shows_all_progress_without_calling_the_model() {
        let mut app = App::detached();
        let plan = crate::plan::Plan::parse(&serde_json::json!({"plan": [
            {"step": "inspect", "status": "completed"},
            {"step": "old approach", "status": "skipped", "reason": "superseded"},
            {"step": "verify", "status": "pending"}
        ]}))
        .unwrap();
        app.session.on_agent(crate::agent::AgentEvent::Plan(plan));
        app.input.set("/plan".to_string());
        app.submit();
        let entries = app.entries();
        assert!(
            matches!(entries.list.last(), Some(Entry::Info(text)) if text.contains("[x] inspect") && text.contains("[-] old approach: superseded") && text.contains("[ ] verify"))
        );
        assert!(!app.working);
    }

    #[tokio::test]
    async fn bg_lists_what_runs_and_bg_kill_stops_one() {
        use crate::background::{Kind, tests::Fake, tests::row};
        let mut app = App::detached();
        let last = |app: &mut App| app.entries().list.last().cloned();
        app.input.set("/bg".to_string());
        app.submit();
        assert!(matches!(last(&mut app), Some(Entry::Info(t)) if t == "background: nothing runs"));
        let dir = crate::tools::temp_dir();
        app.session
            .run_schedules(crate::schedules::Schedules::new(&dir, &dir, "test-session"));
        let store = app.session.schedules().unwrap();
        let reminder = store.remind("in 20m check CI").unwrap();
        let mut mcp = row(Kind::Mcp, "fs", "connected");
        mcp.detail = "project, 4 tools".to_string();
        let fake = Fake::default();
        fake.0.lock().unwrap().push(mcp);
        app.session.watch_background(vec![Box::new(fake)]);

        app.input.set("/bg list".to_string());
        app.submit();
        let Some(Entry::Info(listed)) = last(&mut app) else {
            panic!("{:?}", last(&mut app));
        };
        assert!(listed.starts_with("background: 2 · "), "{listed}");
        assert!(
            listed.contains(&format!("\n  schedule {}  check CI  ", reminder.id)),
            "{listed}"
        );
        // Schedule ids are six characters, so the server's is padded to line up.
        assert!(
            listed.contains("\n  mcp      fs      fs label  -  connected\n      project, 4 tools"),
            "{listed}"
        );
        // Nothing reached the model.
        assert!(app.session.queued().is_empty() && !app.working);

        app.input.set(format!("/bg kill {}", reminder.id));
        app.submit();
        assert!(
            matches!(last(&mut app), Some(Entry::Info(t)) if t.starts_with(&format!("cancelled {}", reminder.id)))
        );
        assert!(store.list().unwrap().0.is_empty());
        app.input.set("/bg kill fs".to_string());
        app.submit();
        assert!(
            matches!(last(&mut app), Some(Entry::Error(e)) if e.starts_with("mcp server fs is not stopped here"))
        );
        for bad in ["/bg kill", "/bg stop 3", "/bg kill dog 3"] {
            app.input.set(bad.to_string());
            app.submit();
            assert!(
                matches!(last(&mut app), Some(Entry::Error(e)) if e == crate::background::BG_USAGE),
                "{bad}"
            );
        }
    }

    #[tokio::test]
    async fn private_remind_does_not_save_a_schedule() {
        let mut app = App::detached();
        let dir = crate::tools::temp_dir();
        app.session.run_schedules(crate::schedules::Schedules::new(
            &dir,
            &dir,
            "private-remind",
        ));
        app.session.privacy.begin();
        app.session.privacy.finish(true);
        app.input.set("/remind in 20m PRIVATE_REMINDER".into());
        app.submit();
        assert_eq!(app.session.schedules().unwrap().active(), 0);
        assert!(
            matches!(app.entries().list.last(), Some(Entry::Error(error)) if error.contains("private mode"))
        );
    }

    #[tokio::test]
    async fn remind_sets_a_schedule_and_schedule_lists_and_cancels_it() {
        let mut app = App::detached();
        let last = |app: &mut App| app.entries().list.last().cloned();
        app.input.set("/remind in 20m check CI".to_string());
        app.submit();
        assert!(
            matches!(last(&mut app), Some(Entry::Error(e)) if e.starts_with("schedules are off here"))
        );
        let dir = crate::tools::temp_dir();
        app.session
            .run_schedules(crate::schedules::Schedules::new(&dir, &dir, "test-session"));
        app.input.set("/remind".to_string());
        app.submit();
        assert!(
            matches!(last(&mut app), Some(Entry::Error(e)) if e == crate::schedules::REMIND_USAGE)
        );
        app.input.set("/remind in 20m check CI".to_string());
        app.submit();
        let Some(Entry::Info(set)) = last(&mut app) else {
            panic!("{:?}", last(&mut app));
        };
        let id = set
            .strip_prefix("set ")
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or_else(|| panic!("{set}"))
            .to_string();
        assert!(
            set.starts_with(&format!("set {id} `in 20m` next ")) && set.ends_with(": check CI"),
            "{set}"
        );
        assert_eq!(app.scheduled(), 1);
        // Set, not sent: nothing reached the model.
        assert!(app.session.queued().is_empty() && !app.working);

        app.input.set("/schedule".to_string());
        app.submit();
        assert!(
            matches!(last(&mut app), Some(Entry::Info(t)) if t.starts_with("schedules: 1") && t.contains(&id))
        );
        app.input.set(format!("/schedule cancel {id}"));
        app.submit();
        assert!(matches!(last(&mut app), Some(Entry::Info(t)) if t.starts_with("cancelled ")));
        assert_eq!(app.scheduled(), 0);
        app.input.set("/schedule drop".to_string());
        app.submit();
        assert!(
            matches!(last(&mut app), Some(Entry::Error(e)) if e == crate::schedules::SCHEDULE_USAGE)
        );
    }

    /// Only the listing: `clean` would act on the checkout the tests run in.
    #[test]
    fn worktrees_lists_and_refuses_what_it_does_not_take() {
        let (mut app, _user, _control) = connected();
        app.input.set("/worktrees".to_string());
        app.submit();
        match app.entries().list.last() {
            Some(Entry::Info(text)) => assert!(text.contains("worktree"), "{text}"),
            other => panic!("{other:?}"),
        }
        app.input.set("/worktrees prune".to_string());
        app.submit();
        match app.entries().list.last() {
            Some(Entry::Error(text)) => assert_eq!(text, "/worktrees [clean]: no `prune`"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn statusline_is_set_by_hand_or_by_the_model_and_saved() {
        let (mut app, _user, _control) = connected();
        let last = |app: &mut App| match app.entries().list.last() {
            Some(Entry::Info(text) | Entry::Error(text)) => text.clone(),
            other => panic!("{other:?}"),
        };
        let dir = std::env::temp_dir().join(format!("bhai-statusline-{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.toml");
        app.config_path = Some(path.clone());

        app.input.set("/statusline".to_string());
        app.submit();
        assert!(last(&mut app).contains("$ctx"), "the variables are listed");

        app.input.set("/statusline set $nope".to_string());
        app.submit();
        assert!(last(&mut app).contains("no variable `$nope`"));
        assert!(app.statusline.is_none() && !path.exists());

        app.input
            .set("/statusline set [$model](bold) on $branch".to_string());
        app.submit();
        assert!(last(&mut app).starts_with("status line: [$model](bold) on $branch"));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved, "statusline = \"[$model](bold) on $branch\"\n");

        // A request goes to the model, with the template it is to change.
        let designer = crate::statusline::fake::Designer::new(Ok("$model · $time"));
        app.designer = Some(designer.clone());
        app.input.set("/statusline add the clock".to_string());
        app.submit();
        assert_eq!(last(&mut app), "writing the status line…");
        while app
            .designing
            .as_ref()
            .is_some_and(|slot| slot.lock().unwrap().is_none())
        {
            tokio::task::yield_now().await;
        }
        app.tick();
        assert_eq!(app.statusline.as_ref().unwrap().source, "$model · $time");
        let asked = designer.asked.lock().unwrap().clone();
        assert!(asked[0].contains("[$model](bold) on $branch"), "{asked:?}");
        assert!(
            asked[0].ends_with("What the user wants: add the clock"),
            "{asked:?}"
        );

        app.input.set("/statusline reset".to_string());
        app.submit();
        assert!(app.statusline.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The export is meant to be handed to someone instead of a screenshot, so what it
    /// says about the session has to be the session, not a default the assembly missed.
    #[test]
    fn the_debug_export_carries_the_session_it_was_taken_from() {
        let (mut app, _user, _control) = connected();
        app.session_id = "abc123".to_string();
        app.input.set("/allow Bash(brew install:*)".to_string());
        app.submit();
        app.entries().push(Entry::Command {
            tool: "bash".to_string(),
            summary: "brew install gnupg".to_string(),
        });

        let bundle = app.debug_bundle();
        assert_eq!(bundle.session_id, "abc123");
        assert!(
            bundle
                .session_file
                .as_ref()
                .is_some_and(|f| f.ends_with(".bhai/sessions/abc123.jsonl")),
            "{:?}",
            bundle.session_file
        );
        assert_eq!(bundle.state.model, "gpt-5.5");
        assert_eq!(bundle.backend, "codex");
        assert!(bundle.permissions.contains("Bash(brew install:*)"));

        let dir = std::env::temp_dir().join(format!("bhai-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = crate::debug::export(&bundle, &dir).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("brew install gnupg"), "the transcript");
        assert!(text.contains("- session: abc123"), "the header");
        assert!(text.contains("Bash(brew install:*)"), "the rules");
        assert!(bundle.summary(&path).contains("not profiled"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The export reads no auth file and no environment. Setting either in this process
    /// would need `set_var`, so the test runs itself again as a child with `CODEX_HOME`
    /// at a seeded auth.json and a secret in its environment, and the child checks the
    /// file it writes from a bundle gathered the way `/export-debug` gathers it.
    #[test]
    fn credentials_in_auth_json_and_the_environment_stay_out_of_the_export() {
        const NAME: &str = "credentials_in_auth_json_and_the_environment_stay_out_of_the_export";
        let Ok(secret) = std::env::var("BHAI_TEST_SECRET_TOKEN") else {
            let codex = std::env::temp_dir().join(format!("bhai-codex-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&codex).unwrap();
            std::fs::write(
                codex.join("auth.json"),
                r#"{"tokens":{"access_token":"auth-json-access-7f3a91c2d4e8","refresh_token":"auth-json-refresh-0b6e52f1a9c7"}}"#,
            )
            .unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("app::tests::{NAME}"), "--nocapture"])
                .env("CODEX_HOME", &codex)
                .env("BHAI_TEST_SECRET_TOKEN", "env-secret-token-58d0c3e7b2a4")
                .output()
                .unwrap();
            std::fs::remove_dir_all(&codex).unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };
        let codex = crate::auth::codex_home().unwrap();
        let auth = std::fs::read_to_string(codex.join("auth.json")).unwrap();
        assert!(
            auth.contains("auth-json-access-7f3a91c2d4e8"),
            "the seed is what auth reads"
        );

        let (mut app, _user, _control) = connected();
        app.session_id = "abc123".to_string();
        let held = crate::auth::Auth {
            access_token: "auth-json-access-7f3a91c2d4e8".to_string(),
            account_id: Some("acct".to_string()),
        };
        app.entries().push(Entry::Output(format!("{held:?}")));
        let bundle = app.debug_bundle();
        let dir = std::env::temp_dir().join(format!("bhai-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = crate::debug::export(&bundle, &dir).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(dir).unwrap();

        assert!(text.contains("<redacted>"), "{text}");
        for leaked in [
            "auth-json-access-7f3a91c2d4e8",
            "auth-json-refresh-0b6e52f1a9c7",
            &secret,
        ] {
            assert!(!text.contains(leaked), "{leaked} is in the export");
        }
    }

    #[test]
    fn mcp_reports_and_takes_only_reload() {
        let mut app = App::detached();
        let last = |app: &mut App| match app.entries().list.last() {
            Some(Entry::Info(text) | Entry::Error(text)) => text.clone(),
            other => panic!("{other:?}"),
        };
        app.input.set("/mcp".to_string());
        app.submit();
        assert!(last(&mut app).starts_with("mcp: off"));
        for wrong in ["/mcp restart x", "/mcp reload", "/mcp reload a b"] {
            app.input.set(wrong.to_string());
            app.submit();
            assert_eq!(last(&mut app), "usage: /mcp [reload <server>]", "{wrong}");
        }
        // With MCP off there is nothing to reload, which the report says.
        app.input.set("/mcp reload x".to_string());
        app.submit();
        assert!(last(&mut app).starts_with("mcp: off"));
    }

    #[tokio::test]
    async fn model_on_its_own_opens_the_picker() {
        let (mut app, _user, _control) = connected();
        app.input.set("/model".to_string());
        app.submit();
        let picker = app.picker.as_ref().expect("the picker is up");
        assert!(
            picker.catalogue.is_none(),
            "the lists are still being asked for"
        );
        // Escape closes it without touching the session.
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.picker.is_none());
        assert_eq!(app.model, "gpt-5.5");
    }

    #[tokio::test]
    async fn the_default_is_saved_and_the_session_stays() {
        let (mut app, _user, _control) = connected();
        let last = |app: &mut App| match app.entries().list.last() {
            Some(Entry::Info(text) | Entry::Error(text)) => text.clone(),
            other => panic!("{other:?}"),
        };
        let dir = std::env::temp_dir().join(format!("bhai-default-{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.toml");
        app.config_path = Some(path.clone());
        let session = app.session.state();

        // The picker opens on the default, and enter saves rather than switches.
        app.input.set("/model-default-global".to_string());
        app.submit();
        let picker = app.picker.as_mut().expect("the picker is up");
        assert!(picker.default);
        picker.fill(crate::models::Catalogue {
            models: vec![crate::models::Model {
                id: "ollama:gemma4:e2b".to_string(),
                label: "gemma4:e2b".to_string(),
                detail: String::new(),
                efforts: Vec::new(),
                default_effort: None,
                window: None,
            }],
            notes: Vec::new(),
        });
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.picker.is_none());
        // An Ollama model takes no effort, so none is written.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = \"ollama:gemma4:e2b\"\n"
        );
        assert!(last(&mut app).starts_with("default: ollama:gemma4:e2b, saved in"));
        app.input.set("/effort-default high".to_string());
        app.submit();
        assert!(last(&mut app).contains("on Ollama, which takes no effort"));

        app.input
            .set("/model-default-global gpt-5.5 xhigh".to_string());
        app.submit();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = \"gpt-5.5\"\neffort = \"xhigh\"\n"
        );
        app.input.set("/effort-default loud".to_string());
        app.submit();
        assert!(last(&mut app).starts_with("unknown effort loud"));
        app.input.set("/effort-default low".to_string());
        app.submit();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = \"gpt-5.5\"\neffort = \"low\"\n"
        );
        app.input.set("/effort-default".to_string());
        app.submit();
        assert!(last(&mut app).starts_with("default effort: low."));

        let project = dir.join("project/.bhai/config.toml");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        std::fs::write(&project, "private = true\n").unwrap();
        app.project_config_path = Some(project.clone());
        app.input.set("/model-default-project gpt-5.5 high".into());
        app.submit();
        assert_eq!(
            std::fs::read_to_string(&project).unwrap(),
            "private = true\nmodel = \"gpt-5.5\"\neffort = \"high\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = \"gpt-5.5\"\neffort = \"low\"\n"
        );
        app.input.set("/model-default-project".into());
        app.submit();
        let picker = app.picker.as_mut().unwrap();
        assert!(picker.project);
        picker.fill(crate::models::Catalogue {
            models: vec![crate::models::Model {
                id: "ollama:gemma4:e2b".into(),
                label: "gemma4:e2b".into(),
                detail: String::new(),
                efforts: Vec::new(),
                default_effort: None,
                window: None,
            }],
            notes: Vec::new(),
        });
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            std::fs::read_to_string(&project)
                .unwrap()
                .contains("model = \"ollama:gemma4:e2b\"")
        );
        app.input.set("/effort-default medium".into());
        app.submit();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "model = \"gpt-5.5\"\neffort = \"medium\"\n"
        );

        let now = app.session.state();
        assert_eq!((now.model, now.effort), (session.model, session.effort));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn model_with_a_name_switches_without_asking() {
        let (mut app, _user, _control) = connected();
        app.input.set("/model ollama:gemma4:e2b".to_string());
        app.submit();
        assert!(app.picker.is_none(), "a named model asks nothing");
        let state = app.session.state();
        assert_eq!(state.model, "ollama:gemma4:e2b");
        assert_eq!(state.effort, "medium", "the effort is left as it was");

        app.input.set("/model gpt-5.5 xhigh".to_string());
        app.submit();
        let state = app.session.state();
        assert_eq!(
            (state.model.as_str(), state.effort.as_str()),
            ("gpt-5.5", "xhigh")
        );
    }

    #[test]
    fn a_switch_takes_the_new_models_reported_window() {
        let (mut app, _user, _control) = connected();
        app.model = "gpt-5.5".to_string();
        app.limits.reported = Some(272_000);
        app.switch_model("gpt-6-astra".to_string(), "low".to_string(), Some(400_000));
        assert_eq!(app.limits.reported, Some(400_000));
        // Named by hand, the old model's window does not carry over to the new one.
        app.model = "gpt-6-astra".to_string();
        app.switch_model("gpt-5.5".to_string(), "low".to_string(), None);
        assert_eq!(app.limits.reported, None);
    }

    #[test]
    fn up_on_an_empty_prompt_takes_the_queue_back() {
        let (mut app, _user, _control) = connected();
        for text in ["a", "fix the test", "then ship it"] {
            app.input.set(text.to_string());
            app.submit();
        }
        app.queued = app.session.queued();
        assert_eq!(app.queued.len(), 2);

        // With something typed, up is the history's as before.
        app.input.set("draft".to_string());
        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.queued.len(), 2);

        app.input.set(String::new());
        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "fix the test\nthen ship it");
        assert!(app.queued.is_empty());
        assert!(app.session.queued().is_empty());
    }

    #[test]
    fn effort_keeps_the_model() {
        let (mut app, _user, _control) = connected();
        app.input.set("/effort xhigh".to_string());
        app.submit();
        let state = app.session.state();
        assert_eq!(
            (state.model.as_str(), state.effort.as_str()),
            (app.model.as_str(), "xhigh")
        );
    }

    #[test]
    fn the_status_bar_follows_the_switch() {
        let (mut app, _user, _control) = connected();
        app.input.set("/model gpt-5.5 low".to_string());
        app.submit();
        // The session publishes the switch; the bar reads what the event carries.
        app.on_event(Event::Model {
            model: "gpt-5.5".to_string(),
            effort: "low".to_string(),
        });
        assert_eq!(
            (app.model.as_str(), app.effort.as_str()),
            ("gpt-5.5", "low")
        );
    }

    #[test]
    fn a_switch_is_refused_while_a_turn_runs() {
        let (mut app, _user, _control) = connected();
        app.input.set("hello".to_string());
        app.submit();
        app.on_event(Event::User("hello".to_string()));
        app.input.set("/model gpt-5.5 low".to_string());
        app.submit();
        assert_eq!(app.session.state().model, "gpt-5.5");
        let entries = app.entries();
        let last = entries.list.last().unwrap();
        assert!(
            matches!(last, Entry::Error(text) if text.contains("a turn is already running")),
            "{last:?}"
        );
    }

    #[test]
    fn switch_notice_shows_the_command() {
        assert_eq!(
            switch_notice("general", ""),
            "identity: general. Usage: /as <name>"
        );
        assert!(switch_notice("general", "router").ends_with("run: bhai --as router"));
    }

    #[test]
    fn automatic_events_start_turns_and_drain_the_visible_queue() {
        let mut app = App::detached();
        app.queued = vec!["monitor wake".into()];
        app.on_event(Event::Automatic {
            text: "monitor wake".into(),
            steered: false,
        });
        assert!(app.working);
        assert!(app.queued.is_empty());
        app.queued = vec!["another wake".into()];
        app.on_event(Event::Automatic {
            text: "another wake".into(),
            steered: true,
        });
        assert!(app.queued.is_empty());
    }

    #[test]
    fn the_queue_count_follows_the_events() {
        let mut app = App::detached();
        let queued = |position| Event::Queued {
            position,
            text: format!("p{position}"),
        };
        app.follow = false;
        app.on_event(queued(1));
        app.on_event(queued(2));
        assert_eq!(app.queued, ["p1", "p2"]);
        // A queued prompt scrolls into view like a message that starts a turn.
        assert!(app.follow);
        // The front of the queue starting is a user message like any other, and it
        // leaves the queue as it joins the transcript.
        app.on_event(Event::User("p1".to_string()));
        assert_eq!(app.queued, ["p2"]);
        // An interrupt stops the turn and leaves the panel alone: what is waiting is
        // still waiting, and the front of it starts once the cancelled turn ends.
        app.on_event(Event::Interrupted);
        assert_eq!(app.queued, ["p2"]);
        app.on_event(Event::User("p2".to_string()));
        assert!(app.queued.is_empty());
        app.on_event(Event::User("fresh".to_string()));
        assert!(app.queued.is_empty());
    }

    #[test]
    fn queue_report_lists_the_waiting_prompts() {
        assert_eq!(
            queue_report(&[]),
            "queue: nothing waiting. /queue clear drops what is."
        );
        let queued = ["fix the test".to_string(), "then\nship it".to_string()];
        assert_eq!(
            queue_report(&queued),
            "queue: 2 waiting\n  1. fix the test\n  2. then"
        );
    }

    #[test]
    fn skills_report_lists_source_and_cost() {
        assert_eq!(skills_report(&[]), "skills: none loaded");
        let skill = Skill {
            name: "pdf".to_string(),
            description: "Read PDFs.".to_string(),
            dir: "/s/pdf".into(),
            source: "~/.claude/skills".to_string(),
        };
        // "- pdf: Read PDFs." plus its newline is 18 bytes.
        assert_eq!(
            skills_report(&[skill]),
            "skills: 1 listed, about 5 tokens\n    5 tok  pdf  (~/.claude/skills)"
        );
    }

    #[test]
    fn typing_inserts_characters() {
        assert_eq!(
            input_request(key(KeyCode::Char('x'), KeyModifiers::NONE)),
            Some(InputRequest::InsertChar('x'))
        );
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    #[test]
    fn modified_enter_and_ctrl_j_insert_newlines() {
        let mut app = App::detached();
        type_text(&mut app, "a");
        app.on_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
        type_text(&mut app, "b");
        app.on_key(key(KeyCode::Enter, KeyModifiers::ALT));
        app.on_key(key(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "a\nb\n\n");
        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input.cursor_position(80), (1, 0));
    }

    #[test]
    fn shift_arrows_select_and_ctrl_y_picks_what_to_copy() {
        let mut app = App::detached();
        app.on_key(key(KeyCode::Char('h'), KeyModifiers::NONE));
        app.on_key(key(KeyCode::Char('i'), KeyModifiers::NONE));
        assert_eq!(app.copy_text(), "hi");
        app.on_key(key(KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(app.input.selected().as_deref(), Some("i"));
        assert_eq!(app.copy_text(), "i");
        // A move without shift drops the selection, so ctrl+y copies it all again.
        app.on_key(key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.input.selection(), None);
        assert_eq!(app.copy_text(), "hi");
        // ctrl+a takes the lot, and the next char typed replaces it.
        app.on_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.copy_text(), "hi");
        app.on_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(app.input.value(), "x");
        assert_eq!(app.input.selection(), None);
    }

    /// A click arrives as a column. With a two-column character on the line, the column
    /// and the character index part ways, and a selection read at the column takes the
    /// wrong text.
    #[test]
    fn a_click_on_a_wide_character_selects_that_character() {
        let mut app = transcript(&["私はねこです", "one two"]);
        // Columns 2 and 3 are both the second character.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 2, 0));
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 3, 0));
        assert_eq!(app.selected_text().as_deref(), Some("は"));
        // Across the whole row and onto the next line.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 0, 0));
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 2, 1));
        assert_eq!(app.selected_text().as_deref(), Some("私はねこです\none"));
    }

    /// A consumer that falls behind has events dropped, not delayed. Everything the
    /// stream sets would stay wrong until the next turn said otherwise.
    #[test]
    fn a_resync_reads_the_running_state_back_from_the_session() {
        let (tx_user, _rx_user) = tokio::sync::mpsc::channel(1);
        let (tx_control, _rx_control) = tokio::sync::mpsc::channel(1);
        let session = Session::new(
            "m".to_string(),
            "medium".to_string(),
            "general".to_string(),
            tx_user,
            tx_control,
            Arc::default(),
            Arc::default(),
            None,
        );
        let mut app = App::new(Arc::clone(&session));
        // What the dropped events would have set: a turn started and the mode cycled.
        session.submit("go".to_string()).unwrap();
        session.set_mode(Mode::Bypass);
        assert!(!app.working && app.mode == Mode::Ask);

        app.resync();
        assert!(app.working);
        assert_eq!(app.mode, Mode::Bypass);
        assert_eq!(app.model, "m");
        // Token counts are summed from the stream, so a resync must not add them again.
        assert_eq!((app.tokens_in, app.tokens_out), (0, 0));
    }

    #[test]
    fn an_approval_read_back_on_resync_still_ignores_an_immediate_y() {
        let mut app = App::detached();
        let (reply, mut answered) = tokio::sync::oneshot::channel();
        app.session().on_agent(crate::agent::AgentEvent::Approval {
            child: false,
            tool: "bash".to_string(),
            command: "ls".to_string(),
            preview: None,
            offers: crate::permissions::Offers::default(),
            reply,
        });
        app.resync();
        assert!(app.pending.is_some());
        app.approval_seen = true;
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(app.pending.is_some());
        assert!(answered.try_recv().is_err());
    }

    fn transcript(lines: &[&str]) -> App {
        let mut app = App::detached();
        app.lines = lines.iter().map(|l| l.to_string()).collect();
        app.transcript_area = Some(Rect::new(0, 0, 40, lines.len() as u16));
        app
    }

    fn at(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn a_double_click_takes_the_word_and_a_triple_the_line() {
        let mut app = transcript(&["hello wide world"]);
        let down = at(MouseEventKind::Down(MouseButton::Left), 8, 0);
        app.on_mouse(down);
        app.on_mouse(down);
        assert_eq!(app.selected_text().as_deref(), Some("wide"));
        app.on_mouse(down);
        assert_eq!(app.selected_text().as_deref(), Some("hello wide world"));
        // The count rounds, so a fourth press starts over and selects nothing.
        app.on_mouse(down);
        assert_eq!(app.selection, None);
        // A double click on the space between words takes the space.
        let space = at(MouseEventKind::Down(MouseButton::Left), 5, 0);
        app.on_mouse(space);
        app.on_mouse(space);
        assert_eq!(app.selected_text(), None, "a space alone trims to nothing");
    }

    #[test]
    fn a_drag_that_never_left_the_press_cell_stays_a_click() {
        let mut app = transcript(&["one two"]);
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 4, 0));
        assert!(!app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 4, 0)));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 4, 0));
        assert_eq!(app.selection, None);
    }

    #[test]
    fn a_drag_selects_across_lines_and_ctrl_y_copies_it() {
        let mut app = transcript(&["one two", "three   ", "four"]);
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 4, 0));
        assert_eq!(app.selection, None, "the press alone selects nothing");
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 3, 2));
        // Both end cells are included, and each line loses its trailing spaces.
        assert_eq!(app.selected_text().as_deref(), Some("two\nthree\nfour"));
        assert_eq!(app.copy_text(), "two\nthree\nfour");
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 3, 2));
        assert_eq!(app.copy_text(), "two\nthree\nfour", "the release keeps it");
        // The release copied it without being asked, and said so on the border.
        assert_eq!(
            clipboard::last_copied().as_deref(),
            Some("two\nthree\nfour")
        );
        assert_eq!(app.copied.map(|c| c.chars), Some(14));
        // A drag back up the way it came selects the same span.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 3, 2));
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 4, 0));
        assert_eq!(app.selected_text().as_deref(), Some("two\nthree\nfour"));

        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.selection, None, "esc clears it");
        assert_eq!(app.copy_text(), "", "back to the empty input");
    }

    #[test]
    fn ctrl_y_says_when_the_copy_was_cut_short() {
        let mut app = App::detached();
        app.input.set("a".repeat(100_001));
        app.on_key(key(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(clipboard::last_copied().map(|t| t.len()), Some(100_000));
        match app.entries().list.last() {
            Some(Entry::Info(text)) => assert_eq!(
                text,
                "copied 100000 of 100001 chars (OSC 52 caps at 100 KB)"
            ),
            other => panic!("{other:?}"),
        }
    }

    /// A transcript taller than the view it is drawn in, with a row above it so both
    /// edges can be dragged past.
    fn scrolled(lines: usize, height: u16) -> App {
        let mut app = App::detached();
        app.lines = (0..lines).map(|i| format!("line {i}")).collect();
        app.transcript_area = Some(Rect::new(0, 1, 40, height));
        app.max_scroll = lines - height as usize;
        app.follow = false;
        app
    }

    thread_local! {
        static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record(url: &str) -> std::io::Result<()> {
        OPENED.with(|opened| opened.borrow_mut().push(url.to_string()));
        Ok(())
    }

    fn opened() -> Vec<String> {
        OPENED.with(|opened| std::mem::take(&mut *opened.borrow_mut()))
    }

    /// A link wrapped from the end of row 1 to the start of row 2, and a file link on
    /// row 3, as the renderer would leave them.
    fn linked() -> App {
        let mut app = scrolled(20, 4);
        app.opener = record;
        app.links = vec![
            crate::links::Shown {
                target: "https://example.com".to_string(),
                spans: vec![(1, 30..40), (2, 0..8)],
            },
            crate::links::Shown {
                target: "file:///etc/hosts".to_string(),
                spans: vec![(3, 0..10)],
            },
        ];
        app
    }

    #[test]
    fn the_pointer_on_any_row_of_a_link_hovers_all_of_it() {
        let mut app = linked();
        assert!(app.on_mouse(at(MouseEventKind::Moved, 3, 2)));
        assert_eq!(
            app.hovered_link().map(|link| link.target.as_str()),
            Some("https://example.com")
        );
        // Along the same link is no change; off it clears the hover.
        app.on_mouse(at(MouseEventKind::Moved, 35, 1));
        assert!(app.hovered_link().is_some());
        app.on_mouse(at(MouseEventKind::Moved, 20, 1));
        assert!(app.hovered_link().is_none());
        // A file link never hovers, as a click would not open it.
        app.on_mouse(at(MouseEventKind::Moved, 2, 3));
        assert!(app.hovered_link().is_none());
    }

    #[test]
    fn a_scroll_takes_the_hover_off() {
        let mut app = linked();
        app.on_mouse(at(MouseEventKind::Moved, 3, 2));
        app.on_mouse(at(MouseEventKind::ScrollDown, 3, 2));
        assert!(app.hovered_link().is_none());
        // The next move hovers whatever the scroll brought under it.
        app.on_mouse(at(MouseEventKind::Moved, 3, 2));
        assert!(app.hovered_link().is_some());
    }

    #[test]
    fn a_click_on_a_link_opens_it_and_a_drag_over_it_selects() {
        let mut app = linked();
        opened();
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 4, 2));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 4, 2));
        assert_eq!(opened(), ["https://example.com"]);
        assert!(app.pinned.is_empty(), "the click went to the link alone");

        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 32, 1));
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 2, 2));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 2, 2));
        assert!(opened().is_empty());
        assert!(app.selection.is_some());

        // A press that leaves a selection behind, a double click, opens nothing.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 5, 2));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 5, 2));
        opened();
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 5, 2));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 5, 2));
        assert!(app.selection.is_some());
        assert!(opened().is_empty());

        // A file link is no web link, so the click is an ordinary one.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 2, 3));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 2, 3));
        assert!(opened().is_empty());
    }

    #[test]
    fn an_idle_tick_asks_for_no_redraw_and_a_busy_one_does() {
        let mut app = App::detached();
        app.tick();
        // The wall clock moves on once a second, which a run of ticks may straddle once.
        let redraws = (0..10).filter(|_| app.tick()).count();
        assert!(redraws <= 1, "{redraws} redraws while idle");

        app.working = true;
        let spinner = app.spinner;
        assert!((0..3).all(|_| app.tick()));
        assert_eq!(app.spinner, spinner + 3);
    }

    /// The whole point of a drag: the text worth copying is usually longer than the
    /// window, and a selection that stopped at the bottom row could never reach it.
    #[test]
    fn a_drag_past_the_bottom_edge_scrolls_and_keeps_selecting() {
        let mut app = scrolled(20, 4);
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 0, 1));
        // One row below the transcript: two lines a step, and the line it lands on is
        // taken whole, since the drag has travelled over it.
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 0, 5));
        assert_eq!(app.scroll, 2);
        assert_eq!(
            app.selected_text().as_deref(),
            Some("line 0\nline 1\nline 2\nline 3\nline 4\nline 5")
        );

        // Held there, the pointer says nothing more, so the tick carries it on.
        app.tick();
        assert_eq!(app.scroll, 4);
        assert!(app.selected_text().unwrap().ends_with("line 7"));
        for _ in 0..40 {
            app.tick();
        }
        assert_eq!(app.scroll, app.max_scroll, "it stops at the end");
        assert!(app.selected_text().unwrap().ends_with("line 19"));

        // The release ends it: the tick has nothing left to carry.
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 0, 5));
        let (scroll, selected) = (app.scroll, app.selected_text());
        app.tick();
        assert_eq!((app.scroll, app.selected_text()), (scroll, selected));
    }

    #[test]
    fn a_drag_past_the_top_edge_scrolls_back_up() {
        let mut app = scrolled(20, 4);
        app.scroll = 10;
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 6, 2));
        // Above the transcript: the top line in view, and none of it, so the drag holds
        // what it has passed over rather than the line it is heading into.
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 0, 0));
        assert_eq!(app.scroll, 8);
        assert_eq!(
            app.selected_text().as_deref(),
            Some("line 8\nline 9\nline 10\nline 11")
        );
        app.tick();
        assert_eq!(app.scroll, 6);
        assert!(app.selected_text().unwrap().starts_with("line 6\n"));
    }

    /// A drag runs out of transcript at the last row in view, not at the edge of the
    /// window, so that is where it starts pulling more of it into view.
    #[test]
    fn the_last_row_in_view_scrolls_without_leaving_the_transcript() {
        let mut app = scrolled(20, 4);
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 0, 1));
        // Row 4 is the last of the four in view, and the pointer is still inside it.
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 6, 4));
        assert_eq!(app.scroll, 1, "one line, the plain rate");
        app.tick();
        app.tick();
        assert_eq!(app.scroll, 3);
        assert!(app.selected_text().unwrap().ends_with("line 6"));

        // The first row does the same the other way, and a row in between does nothing.
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 6, 1));
        assert_eq!(app.scroll, 2);
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 6, 2));
        let scroll = app.scroll;
        app.tick();
        assert_eq!(app.scroll, scroll, "the middle of the view holds still");
    }

    #[test]
    fn ctrl_a_takes_the_whole_transcript_when_nothing_is_drafted() {
        let mut app = scrolled(4, 2);
        app.on_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(
            app.copy_text(),
            "line 0\nline 1\nline 2\nline 3",
            "every line, not the two in view"
        );
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.selection, None);

        // A draft in the prompt is what ctrl+a is for while there is one.
        app.input.set("half a thought".to_string());
        app.on_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.selection, None, "the transcript is left alone");
        assert_eq!(app.copy_text(), "half a thought");
    }

    /// The other way to reach text that is off screen, for anyone who would rather
    /// scroll than hold the pointer past the edge.
    #[test]
    fn the_wheel_takes_a_running_drag_with_it() {
        let mut app = scrolled(20, 4);
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 0, 1));
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 6, 2));
        assert_eq!(app.selected_text().as_deref(), Some("line 0\nline 1"));
        app.on_mouse(at(MouseEventKind::ScrollDown, 6, 2));
        assert_eq!(app.scroll, 3);
        // The pointer has not moved, so the head is whatever the wheel brought under it.
        assert_eq!(
            app.selected_text().as_deref(),
            Some("line 0\nline 1\nline 2\nline 3\nline 4")
        );
        // With no drag under way the wheel only scrolls.
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 6, 2));
        let selected = app.selected_text();
        app.on_mouse(at(MouseEventKind::ScrollDown, 6, 2));
        assert_eq!(app.scroll, 6);
        assert_eq!(app.selected_text(), selected);
    }

    #[test]
    fn a_click_that_selects_nothing_copies_nothing() {
        let mut app = transcript(&["one two"]);
        app.input.set("a draft".to_string());
        // A plain click in the transcript, then one in the input: neither selects, so
        // neither may put the draft or the line on the clipboard.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 2, 0));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 2, 0));
        assert_eq!(app.copied, None);
        let row = app.transcript_area.unwrap().bottom() + 1;
        app.input_area = Some((Rect::new(0, row, 40, 1), 0, 40));
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 1, row));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 1, row));
        assert_eq!(app.copied, None);
        assert_eq!(app.input.value(), "a draft", "and the draft is untouched");
    }

    #[test]
    fn mouse_toggles_capture_and_says_which_way() {
        let mut app = transcript(&["one"]);
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 0, 0));
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 2, 0));
        assert!(app.selection.is_some());
        type_text(&mut app, "/mouse");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.mouse);
        assert_eq!(app.selection, None, "the selection goes with the capture");
        assert!(
            matches!(app.entries().list.last(), Some(Entry::Info(t)) if t.starts_with("mouse: off"))
        );
        type_text(&mut app, "/mouse");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.mouse);
        assert!(
            matches!(app.entries().list.last(), Some(Entry::Info(t)) if t.starts_with("mouse: on"))
        );
    }

    /// A wake is a turn nobody typed. Without this the spinner and the child panel stay
    /// off for its whole duration and a trailing failure still offers `[click to retry]`.
    #[test]
    fn a_landing_report_puts_the_tui_back_to_work_without_moving_the_view() {
        let mut app = App::detached();
        app.scroll = 7;
        app.follow = false;
        app.on_event(Event::Resumed("clean up".to_string()));
        assert!(app.working);
        assert!(
            !app.follow,
            "a report must not yank a scrolled-up reader down"
        );
        assert_eq!(app.scroll, 7);

        app.on_event(Event::TurnEnd);
        assert!(!app.working);
    }

    #[test]
    fn paste_inserts_newlines_without_submitting() {
        let mut app = App::detached();
        app.on_paste("one\ntwo\n");
        assert_eq!(app.input.value(), "one\ntwo\n");
        assert!(!app.working);
        assert!(app.history.prev("").is_none(), "nothing was submitted");
    }

    #[test]
    fn a_pasted_image_or_image_path_is_attached_and_sent_with_the_prompt() {
        let encoded = |width, height, format| {
            let image = image::RgbaImage::from_pixel(width, height, image::Rgba([9, 9, 9, 255]));
            let mut out = std::io::Cursor::new(Vec::new());
            image.write_to(&mut out, format).unwrap();
            out.into_inner()
        };
        let png = encoded(3000, 1500, image::ImageFormat::Png);
        let (mut app, mut user, _control) = connected();
        type_text(&mut app, "compare ");
        // ctrl+v with an image on the clipboard, and a terminal's empty paste of one.
        clipboard::set_image(Some(png.clone()));
        app.on_key(key(KeyCode::Char('v'), KeyModifiers::CONTROL));
        app.on_paste("");
        clipboard::set_image(None);
        // A file dropped on the terminal arrives as its path.
        let dir = crate::tools::temp_dir();
        let gif = dir.join("a shot.gif");
        std::fs::write(&gif, encoded(4, 4, image::ImageFormat::Gif)).unwrap();
        app.on_paste(&format!("'{}'", gif.display()));
        // One that does not decode is not attached.
        let broken = dir.join("broken.png");
        std::fs::write(&broken, b"\x89PNG\r\n\x1a\n").unwrap();
        app.on_paste(&broken.display().to_string());
        // A path to something that is not an image stays text.
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, "plain").unwrap();
        app.on_paste(&format!(" {}", notes.display()));
        assert_eq!(
            app.input.value(),
            format!("compare [image #1][image #2][image #3] {}", notes.display())
        );

        // The second is deleted from the text, so only two go.
        app.input.set(format!(
            "compare [image #1] and [image #3] {}",
            notes.display()
        ));
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let sent = user.try_recv().unwrap();
        assert!(sent.text.starts_with("compare [image #1] and [image #3]"));
        let mimes: Vec<&str> = sent.images.iter().map(|i| i.mime.as_str()).collect();
        assert_eq!(mimes, ["image/png", "image/gif"]);
        // The large one goes scaled, as the model is sent it.
        let scaled = crate::images::prepare(&png).unwrap();
        assert_eq!(sent.images[0], scaled.image);
        let said = app.session.entries().list.iter().any(|entry| {
            matches!(entry, Entry::Info(note) if note == "[image scaled from 3000x1500 to 1773x886]")
        });
        assert!(said);
        assert!(app.session.entries().list.iter().any(|entry| {
            matches!(entry, Entry::Error(e) if e.contains("could not attach the image"))
        }));

        // Nothing carries over to the next prompt.
        type_text(&mut app, "and now [image #1]");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        app.session.on_agent(crate::agent::AgentEvent::TurnEnd);
        assert!(user.try_recv().unwrap().images.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_arrows_walk_the_history_and_move_inside_a_multi_line_prompt() {
        let mut app = App::detached();
        for text in ["/permissions", "/skills"] {
            type_text(&mut app, text);
            app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        }
        let up = |app: &mut App| app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        let down = |app: &mut App| app.on_key(key(KeyCode::Down, KeyModifiers::NONE));

        // From an empty prompt, up walks back and down walks forward again.
        up(&mut app);
        assert_eq!(app.input.value(), "/skills");
        assert_eq!(app.menu, None, "a recalled command keeps the arrows");
        up(&mut app);
        assert_eq!(app.input.value(), "/permissions");
        up(&mut app);
        assert_eq!(app.input.value(), "/permissions", "the oldest one stays");
        down(&mut app);
        assert_eq!(app.input.value(), "/skills");
        down(&mut app);
        assert_eq!(app.input.value(), "", "back to the draft");
        down(&mut app);
        assert_eq!(app.input.value(), "", "and no further");

        // Inside a prompt of several rows the arrows move between them instead, and
        // only walk the history off the top or the bottom of it.
        let mut app = App::detached();
        app.history.push("earlier").unwrap();
        type_text(&mut app, "one");
        app.on_key(key(KeyCode::Enter, KeyModifiers::ALT));
        type_text(&mut app, "two");
        assert_eq!(app.input_rows(), 2);
        up(&mut app);
        assert_eq!(
            app.input.value(),
            "one\ntwo",
            "it moved a row, not a prompt"
        );
        assert_eq!(app.input.cursor(), 3);
        up(&mut app);
        assert_eq!(app.input.value(), "earlier");
        down(&mut app);
        assert_eq!(app.input.value(), "one\ntwo", "the draft comes back");
    }

    #[cfg(feature = "dictation")]
    #[test]
    fn ctrl_space_dictates_into_the_prompt_at_the_cursor() {
        use crate::dictation::{Dictation, Settings, Status};
        let sh = |script: &str| {
            ["sh", "-c", script, "sh", "{wav}"]
                .map(String::from)
                .to_vec()
        };
        let ctrl_space = || key(KeyCode::Char(' '), KeyModifiers::CONTROL);
        let mut app = App::detached();
        app.on_key(ctrl_space());
        let said = |app: &App| app.entries().list.last().map(|e| format!("{e:?}"));
        assert!(said(&app).unwrap().contains("dictation is off"));

        app.dictation = Some(Dictation::new(Settings {
            record: sh("head -c 100 /dev/zero > \"$1\"; exec sleep 30"),
            transcribe: sh("echo ' and the parser'"),
            model: None,
        }));
        app.input.set("fix the lexer".to_string());
        app.on_key(ctrl_space());
        let status = |app: &App| app.dictation.as_ref().unwrap().status();
        assert_eq!(status(&app), Status::Recording);
        // esc drops it, and the next ctrl+space starts afresh.
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(status(&app), Status::Idle);
        app.on_key(ctrl_space());
        app.dictation.as_ref().unwrap().wait_for_audio(100);
        app.on_key(ctrl_space());
        // esc while transcribing, as to interrupt a turn, leaves the transcript coming.
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(status(&app), Status::Transcribing);
        let deadline = Instant::now() + Duration::from_secs(10);
        while status(&app) != Status::Idle {
            assert!(Instant::now() < deadline, "no transcript");
            std::thread::sleep(Duration::from_millis(10));
            app.tick();
        }
        assert_eq!(app.input.value(), "fix the lexer and the parser");
    }

    #[test]
    fn ctrl_up_and_down_scroll_the_transcript() {
        let mut app = transcript(&["one", "two", "three"]);
        app.max_scroll = 2;
        app.on_key(key(KeyCode::Down, KeyModifiers::CONTROL));
        assert_eq!(app.scroll, 1);
        app.on_key(key(KeyCode::Up, KeyModifiers::CONTROL));
        assert_eq!(app.scroll, 0);
        assert!(app.input.is_empty(), "the prompt is untouched");
    }

    #[test]
    fn ctrl_p_and_ctrl_n_walk_history_and_restore_the_draft() {
        let mut app = App::detached();
        type_text(&mut app, "/permissions");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.input.is_empty());
        type_text(&mut app, "draft");
        app.on_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "/permissions");
        app.on_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "/permissions");
        app.on_key(key(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "draft");
    }

    #[test]
    fn sessions_puts_the_picked_session_file_into_the_draft() {
        use crate::sessions::{Details, Header, Summary};

        let summary = |id: &str, first: &str| Summary {
            path: PathBuf::from(format!("/repo/.bhai/sessions/{id}.jsonl")),
            id: id.to_string(),
            modified: std::time::SystemTime::now(),
            details: Ok(Details {
                header: Header::new(id, "default", "gpt-5", "low", std::path::Path::new("/")),
                first: Some(first.to_string()),
                items: 2,
                model: "gpt-5".to_string(),
            }),
        };
        let mut app = App::detached();
        app.session_id = "me".to_string();
        let list = [
            summary("me", "this session"),
            summary("aaa", "fix the parser"),
            summary("bbb", "run the tests"),
        ];
        type_text(&mut app, "as in ");
        app.mention(&list, "tests");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.search.is_none());
        assert_eq!(
            app.input.value(),
            "as in /repo/.bhai/sessions/bbb.jsonl ",
            "the draft is kept and the path goes in at the cursor"
        );

        app.mention(&list, "this session");
        assert_eq!(
            app.search
                .as_mut()
                .unwrap()
                .on_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            crate::search::Pick::Waiting,
            "the session itself is not listed"
        );
    }

    #[test]
    fn a_leading_space_or_a_credential_keeps_a_prompt_out_of_the_history() {
        let mut app = App::detached();
        for text in [
            "/skills",
            " /permissions",
            "/model sk-proj-abcdefghijklmnopqrstuvwxyz",
        ] {
            type_text(&mut app, text);
            app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        }
        assert_eq!(app.history.entries(), ["/skills"]);
    }

    #[test]
    fn ctrl_r_searches_the_history_and_takes_the_pick_into_the_prompt() {
        let mut app = App::detached();
        for text in ["fix the parser", "run the tests", "fix the lexer"] {
            app.history.push(text).unwrap();
        }
        type_text(&mut app, "draft");
        app.on_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(app.search.is_some());
        type_text(&mut app, "fix");
        app.on_paste("\n");
        assert_eq!(app.input.value(), "draft", "the search types into itself");
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.search.is_none());
        assert_eq!(app.input.value(), "draft");

        app.on_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
        type_text(&mut app, "fix");
        app.on_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.search.is_none());
        assert_eq!(app.input.value(), "fix the parser");
        // A walk after the pick starts again from the newest.
        app.on_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "fix the lexer");

        app.on_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.on_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.search.is_none());
        assert_eq!(app.input.value(), "fix the lexer", "ctrl+c only closes it");
    }

    #[test]
    fn prompt_history_command_opens_search_without_recording_itself() {
        let mut app = App::detached();
        type_text(&mut app, "/prompt-history");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.search.as_ref().unwrap().is_empty());
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.search.is_some());
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.search.is_none());
        assert!(app.history.entries().is_empty());

        for text in ["older prompt\nwith two lines", "newer prompt"] {
            app.history.push(text).unwrap();
        }
        type_text(&mut app, "/prompt-history");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        type_text(&mut app, "older");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.search.is_none());
        assert_eq!(app.input.value(), "older prompt\nwith two lines");
        assert_eq!(app.history.entries().len(), 2);
    }

    fn with_skill(name: &str) -> App {
        let mut app = App::detached();
        app.skills = vec![Skill {
            name: name.to_string(),
            description: "Does a thing.".to_string(),
            dir: std::path::PathBuf::from("/s"),
            source: "~/.claude/skills".to_string(),
        }];
        app
    }

    #[test]
    fn the_trust_question_is_modal_and_answered_with_one_key() {
        let gate = || {
            Some(TrustGate {
                root: "/repo".to_string(),
                rules: 0,
                mode: Mode::Auto,
            })
        };
        let mut app = App::detached();
        app.trust_gate = gate();
        // Nothing else reaches the app while it is up.
        type_text(&mut app, "hello");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.input.is_empty());
        assert!(app.trust_gate.is_some());

        app.on_key(key(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(app.trust_gate, None);
        assert!(
            matches!(app.entries().list.last(), Some(Entry::Info(t)) if t.starts_with("not trusted: /repo")),
            "{:?}",
            app.entries().list.last()
        );
        // Answered: the prompt takes keys again.
        type_text(&mut app, "hi");
        assert_eq!(app.input.value(), "hi");

        // Esc is a no, and ctrl+c still leaves.
        let mut app = App::detached();
        app.trust_gate = gate();
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.trust_gate, None);
        let mut app = App::detached();
        app.trust_gate = gate();
        app.on_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
    }

    #[test]
    fn ctrl_g_hands_the_draft_to_the_editor_and_takes_back_what_it_left() {
        let mut app = App::detached();
        type_text(&mut app, "short");
        app.on_key(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(app.editing);
        assert_eq!(app.input.value(), "short");

        app.editing = false;
        app.edited(Ok("short\nand long".to_string()));
        assert_eq!(app.input.value(), "short\nand long");
        assert_eq!(app.input.cursor(), "short\nand long".chars().count());

        // An editor that failed leaves the draft and says why.
        app.edited(Err(anyhow::anyhow!("vi exited with 1")));
        assert_eq!(app.input.value(), "short\nand long");
        assert!(matches!(
            app.entries().list.last(),
            Some(Entry::Error(text)) if text.contains("vi exited")
        ));

        // An approval is modal, so ctrl+g there does nothing.
        let mut app = App::detached();
        app.pending = Some(Approval {
            id: 7,
            tool: "bash".to_string(),
            command: "ls".to_string(),
            preview: None,
            offers: Default::default(),
            risk: Default::default(),
        });
        app.on_key(key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(!app.editing);
    }

    #[test]
    fn ctrl_c_clears_a_draft_and_quits_on_a_second_press() {
        let ctrl = |c| key(KeyCode::Char(c), KeyModifiers::CONTROL);
        let mut app = App::detached();
        type_text(&mut app, "half a thought");
        app.on_key(ctrl('c'));
        assert!(!app.quit);
        assert_eq!(app.input.value(), "");
        // ctrl+z puts it back, once.
        app.on_key(ctrl('z'));
        assert_eq!(app.input.value(), "half a thought");
        app.on_key(ctrl('z'));
        assert_eq!(app.input.value(), "half a thought");

        // Empty: the first press only arms, the second inside the window quits.
        app.on_key(ctrl('c'));
        assert_eq!(app.input.value(), "");
        app.on_key(ctrl('c'));
        assert!(!app.quit);
        app.on_key(ctrl('c'));
        assert!(app.quit);

        // Outside the window it arms again.
        let mut app = App::detached();
        app.on_key(ctrl('c'));
        app.quit_armed = Some(Instant::now() - QUIT_WINDOW * 2);
        app.on_key(ctrl('c'));
        assert!(!app.quit);
    }

    #[test]
    fn esc_returns_an_unanswered_prompt_to_the_editor_without_confirmation() {
        let (mut app, _user, _control) = connected();
        app.session.submit("edit me".to_string()).unwrap();
        app.on_event(Event::User("edit me".into()));
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.entries().list.last(), Some(Entry::User(text)) if text == "edit me"));
        let (reply, mut ready) = tokio::sync::oneshot::channel();
        app.session.on_agent(crate::agent::AgentEvent::EditPrompt {
            text: "edit me".into(),
            images: Vec::new(),
            reply,
        });
        assert!(ready.try_recv().unwrap());
        app.on_event(Event::PromptEdited {
            text: "edit me".into(),
            images: Vec::new(),
        });
        assert_eq!(app.input.value(), "edit me");
        assert!(
            !app.entries()
                .list
                .iter()
                .any(|entry| matches!(entry, Entry::User(_)))
        );
    }

    #[test]
    fn esc_stops_only_the_parent_and_does_nothing_when_only_children_run() {
        let (tx_user, _user) = tokio::sync::mpsc::channel(4);
        let (tx_control, _control) = tokio::sync::mpsc::channel(4);
        let cancel = Arc::new(crate::agent::Cancel::default());
        let session = Session::new(
            "gpt-5.5".into(),
            "medium".into(),
            "general".into(),
            tx_user,
            tx_control,
            Arc::clone(&cancel),
            Arc::default(),
            None,
        );
        let mut app = App::new(Arc::clone(&session));
        session.publish(Event::ChildStarted {
            id: "a1".into(),
            identity: "worker".into(),
            model: "gpt-5.5".into(),
            description: "read the docs".into(),
            task: "go".into(),
        });
        let flag = cancel.child("a1");
        session.submit("go".to_string()).unwrap();
        app.on_event(Event::User("go".into()));
        app.input.set("draft".into());
        let esc = key(KeyCode::Esc, KeyModifiers::NONE);
        app.on_key(esc);
        assert!(cancel.stopped());
        assert!(!flag.load(std::sync::atomic::Ordering::Relaxed));
        session.on_agent(crate::agent::AgentEvent::TurnEnd);
        app.on_event(Event::TurnEnd);
        cancel.clear();
        app.on_key(esc);
        app.on_key(esc);
        assert!(!cancel.stopped());
        assert!(!flag.load(std::sync::atomic::Ordering::Relaxed));
        app.on_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn escape_from_the_markdown_reader_does_not_interrupt_the_parent() {
        let (tx_user, _user) = tokio::sync::mpsc::channel(4);
        let (tx_control, _control) = tokio::sync::mpsc::channel(4);
        let cancel = Arc::new(crate::agent::Cancel::default());
        let session = Session::new(
            "gpt-5.5".into(),
            "medium".into(),
            "general".into(),
            tx_user,
            tx_control,
            Arc::clone(&cancel),
            Arc::default(),
            None,
        );
        let mut app = App::new(Arc::clone(&session));
        session.submit("go".to_string()).unwrap();
        app.on_event(Event::User("go".into()));
        app.reader =
            Some(crate::reader::Reader::open(std::path::Path::new("CHANGELOG.md")).unwrap());
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.reader.is_none());
        assert!(app.working);
        assert!(!cancel.stopped());
    }

    #[test]
    fn esc_keeps_an_existing_draft_instead_of_restoring_a_prompt() {
        let (mut app, _user, _control) = connected();
        app.session.submit("original".to_string()).unwrap();
        app.on_event(Event::User("original".into()));
        app.input.set("draft".into());
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.session.state().resumable);
        assert_eq!(app.input.value(), "draft");
    }

    #[test]
    fn empty_enter_resumes_only_an_interrupted_parent() {
        let (mut app, mut user, mut control) = connected();
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        app.on_key(enter);
        assert!(user.try_recv().is_err());
        assert!(control.try_recv().is_err());
        app.session.submit("go".to_string()).unwrap();
        user.try_recv().unwrap();
        app.on_event(Event::User("go".into()));
        app.session
            .on_agent(crate::agent::AgentEvent::Text("working".into()));
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.session.state().resumable);
        app.on_key(enter);
        assert!(
            control.try_recv().is_err(),
            "wait for cancellation to settle"
        );
        app.session.on_agent(crate::agent::AgentEvent::TurnEnd);
        app.on_event(Event::TurnEnd);
        app.on_key(enter);
        assert!(matches!(
            control.try_recv(),
            Ok(crate::agent::Control::Resume)
        ));
        assert!(user.try_recv().is_err());
        app.session.on_agent(crate::agent::AgentEvent::TurnEnd);
        app.on_event(Event::TurnEnd);
        app.on_key(enter);
        assert!(
            control.try_recv().is_err(),
            "normal completion is not resumable"
        );
    }

    #[test]
    fn typing_a_new_prompt_or_clearing_discards_the_resume_shortcut() {
        let (mut app, mut user, mut control) = connected();
        app.session.submit("go".to_string()).unwrap();
        user.try_recv().unwrap();
        app.on_event(Event::User("go".into()));
        app.session.interrupt_turn();
        app.session.on_agent(crate::agent::AgentEvent::TurnEnd);
        app.on_event(Event::TurnEnd);
        assert!(app.session.can_resume());
        app.input.set("different task".into());
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(user.try_recv().unwrap().text, "different task");
        assert!(!app.session.can_resume());
        assert!(control.try_recv().is_err());
        app.session.interrupt_turn();
        app.session.on_agent(crate::agent::AgentEvent::TurnEnd);
        assert!(app.session.can_resume());
        app.session.clear().unwrap();
        assert!(!app.session.can_resume());
        assert!(matches!(
            control.try_recv(),
            Ok(crate::agent::Control::Clear)
        ));
    }

    #[test]
    fn ctrl_d_quits_at_once_when_idle_and_asks_mid_turn() {
        let ctrl_d = key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        let mut app = App::detached();
        app.on_key(ctrl_d);
        assert!(app.quit);

        let mut app = App::detached();
        app.working = true;
        app.on_key(ctrl_d);
        assert!(!app.quit);
        app.on_key(ctrl_d);
        assert!(app.quit);
    }

    #[test]
    fn the_slash_menu_opens_on_what_is_typed_and_closes_on_esc() {
        let mut app = App::detached();
        type_text(&mut app, "hi");
        assert_eq!(app.menu, None);
        // A name is completed wherever it is typed, but only a path-free `/word`.
        type_text(&mut app, " /dif");
        assert_eq!(app.menu, Some(0));
        assert_eq!(
            app.menu_items().first().map(|i| i.name.clone()),
            Some("diff".to_string())
        );
        // Tab takes the name and leaves the rest of the prompt alone; enter does not
        // run a command written in the middle of a sentence.
        app.on_key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "hi /diff");
        assert_eq!(app.menu, None);
        type_text(&mut app, " and src/ma");
        assert_eq!(app.menu, None, "a path is not a command");

        // Enter mid-sentence sends the prompt rather than taking the highlighted row.
        let mut app = App::detached();
        type_text(&mut app, "look at /dif");
        assert_eq!(app.menu, Some(0));
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "", "it was sent");
        assert_eq!(app.menu, None);

        let mut app = App::detached();
        type_text(&mut app, "/qu");
        assert_eq!(app.menu, Some(0));
        let names: Vec<_> = app.menu_items().iter().map(|i| i.name.clone()).collect();
        assert_eq!(names, ["queue", "quit"]);
        app.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.menu, Some(1));
        app.on_key(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.menu, Some(0), "it wraps round");
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.menu, None);
        assert_eq!(app.input.value(), "/qu", "esc keeps what was typed");
        type_text(&mut app, "e");
        assert_eq!(app.menu, Some(0), "the next keystroke opens it again");
    }

    #[test]
    fn an_at_word_offers_the_project_files_and_enter_writes_the_path() {
        let mut app = App::detached();
        app.files = crate::files::tests::finder();
        type_text(&mut app, "mail me@sr");
        assert_eq!(app.menu, None, "an email address is not a path");

        let mut app = App::detached();
        app.files = crate::files::tests::finder();
        type_text(&mut app, "look at @bash");
        assert_eq!(app.menu, Some(0));
        let names: Vec<_> = app.menu_items().iter().map(|i| i.name.clone()).collect();
        assert_eq!(names, ["src/tools/bash.rs"]);
        // Mid-sentence, enter still takes the row: a half typed path is not a prompt.
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "look at @src/tools/bash.rs ");
        assert_eq!(app.menu, None);
        assert!(
            app.entries()
                .list
                .iter()
                .all(|e| !matches!(e, Entry::User(..)))
        );

        // Tab completes the same way, and the grey tail is the rest of the path.
        type_text(&mut app, "and @src/ma");
        assert_eq!(app.suggestion(), "in.rs");
        app.on_key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            app.input.value(),
            "look at @src/tools/bash.rs and @src/main.rs "
        );
    }

    #[test]
    fn the_file_rows_arrive_on_a_tick_once_the_walk_is_done() {
        let mut app = App::detached();
        let root = std::env::temp_dir().join(format!("bhai-at-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("plan.md"), "").unwrap();
        app.files = crate::files::Finder::new(root);
        // The keystroke starts the walk and does not wait for it.
        type_text(&mut app, "@pl");
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.menu.is_none() {
            assert!(Instant::now() < deadline, "the rows never came");
            app.tick();
            std::thread::yield_now();
        }
        assert_eq!(app.menu_items()[0].name, "plan.md");
    }

    #[test]
    fn enter_runs_the_highlighted_command_and_tab_only_completes_it() {
        let mut app = App::detached();
        type_text(&mut app, "/tok");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.all_badges, "/tokens ran");
        assert!(app.input.is_empty());
        assert_eq!(app.menu, None);

        type_text(&mut app, "/wor");
        app.on_key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "/workflows");
        assert_eq!(app.menu, None, "a completed name does not reopen the menu");

        let mut app = App::detached();
        type_text(&mut app, "/queu");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "/queue ", "one that takes input waits");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(app.entries().list.last(), Some(Entry::Info(t)) if t.starts_with("queue:"))
        );
    }

    #[test]
    fn resync_accepts_source_samples_without_replaying_a_request_start() {
        let mut app = App::detached();
        app.session.mirror(Event::Streaming(true));
        app.resync();
        app.on_event(Event::Output(crate::client::Output::Sample {
            elapsed: Duration::from_secs(2),
            tokens: 100,
            finished: false,
        }));
        assert_eq!(app.speed.counted(), 100);
        assert_eq!(app.speed.rate(Instant::now()), Some(50.0));
    }

    #[test]
    fn resync_accepts_backend_input_timing_without_a_local_request_start() {
        let mut app = App::detached();
        app.session.mirror(Event::Streaming(true));
        app.resync();
        app.on_event(Event::Input(crate::client::Input {
            tokens: 200,
            elapsed: Duration::from_millis(100),
        }));
        assert_eq!(app.speed.prompt_rate(), Some(2000.0));
        app.on_event(Event::Sending(100_000));
        assert_eq!(app.speed.prompt_rate(), None);
    }

    #[test]
    fn the_speed_counts_only_what_the_model_streams() {
        let mut app = App::detached();
        app.on_event(Event::Text("not while idle".to_string()));
        assert_eq!(app.speed.counted(), 0);

        app.on_event(Event::Streaming(true));
        app.on_event(Event::Reasoning("thinking".to_string()));
        app.on_event(Event::Text("hello world".to_string()));
        assert_eq!(
            app.speed.counted(),
            0,
            "display delivery is not source timing"
        );
        let now = Instant::now();
        let mut meter = crate::speed::Meter::default();
        meter.push(now, &app.model, "reasoning".into(), "thinking");
        meter.push(now, &app.model, "text".into(), "hello world");
        app.on_event(Event::Output(meter.finish(&app.model).unwrap()));
        assert_eq!(
            app.speed.counted(),
            5,
            "bytes/4 across each complete stream"
        );

        // A model with a tokenizer of its own is counted with it, not by its bytes.
        let mut gpt = App::detached();
        gpt.model = "gpt-5.6-sol".to_string();
        gpt.on_event(Event::Streaming(true));
        gpt.on_event(Event::Text("hello world".to_string()));
        let mut meter = crate::speed::Meter::default();
        meter.push(now, &gpt.model, "text".into(), "hello world");
        gpt.on_event(Event::Output(meter.finish(&gpt.model).unwrap()));
        assert_eq!(
            gpt.speed.counted(),
            2,
            "o200k_base, as the codex backend uses"
        );

        // The reasoning a call reports but never streamed stays out of it: the rate
        // describes the text on screen, and none of that was.
        let usage = Usage {
            input: 10,
            cached: 0,
            cache_write: 0,
            output: 500,
            reasoning: 480,
        };
        app.on_event(Event::Usage(usage));
        assert_eq!(app.speed.counted(), 5);
        assert_eq!(app.tokens_out, 500, "the totals count all of it");

        // A child's call is the parent's idle time, and so is everything after the end.
        app.on_event(Event::Streaming(false));
        app.on_event(Event::ChildUsage(usage));
        app.on_event(Event::Text("nor after".to_string()));
        assert_eq!(app.speed.counted(), 5);
    }

    #[test]
    fn the_grey_suggestion_is_what_tab_would_fill_in() {
        let mut app = with_skill("commit-helper");
        assert_eq!(app.suggestion(), "", "nothing typed, nothing offered");
        type_text(&mut app, "/co");
        assert_eq!(app.suggestion(), "mpact");
        // It follows the highlighted row, and tab fills in exactly what was grey.
        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.suggestion(), "mmit-helper");
        app.on_key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "/commit-helper ");
        assert_eq!(app.suggestion(), "", "the menu is shut");

        // Nothing grey mid-prompt, where it would read as text.
        let mut app = App::detached();
        type_text(&mut app, "/qu");
        assert_eq!(app.suggestion(), "eue");
        app.on_key(key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.suggestion(), "");
        app.on_key(key(KeyCode::Right, KeyModifiers::NONE));
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.suggestion(), "", "esc shuts it");
    }

    #[test]
    fn a_skill_is_offered_after_the_commands_and_sent_as_a_prompt() {
        let mut app = with_skill("commit-helper");
        type_text(&mut app, "/co");
        let names: Vec<_> = app.menu_items().iter().map(|i| i.name.clone()).collect();
        assert_eq!(
            names,
            [
                "compact",
                "compact-then",
                "context",
                "copy",
                "commit-helper"
            ]
        );

        app.on_key(key(KeyCode::Up, KeyModifiers::NONE));
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "/commit-helper ");
        type_text(&mut app, "only the staged files");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        // The detached session has no agent, so the prompt gets as far as the channel.
        assert!(
            !matches!(app.entries().list.last(), Some(Entry::Error(t)) if t.starts_with("no command")),
            "the skill was recognised"
        );
    }

    #[test]
    fn an_unknown_slash_word_is_refused_but_a_path_is_not() {
        let mut app = App::detached();
        type_text(&mut app, "/nope");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(app.entries().list.last(), Some(Entry::Error(t)) if t.starts_with("no command or skill called /nope")),
            "{:?}",
            app.entries().list.last()
        );

        type_text(&mut app, "/usr/bin/env is missing");
        assert_eq!(app.menu, None);
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            !matches!(app.entries().list.last(), Some(Entry::Error(t)) if t.starts_with("no command")),
            "a path is a prompt, not a command"
        );
    }

    fn asked(
        command: &str,
    ) -> (
        askpass::Request,
        tokio::sync::oneshot::Receiver<Option<Secret>>,
    ) {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let request = askpass::Request {
            command: command.to_string(),
            prompt: "Password:".to_string(),
            reply,
        };
        (request, answer)
    }

    #[test]
    fn a_password_typed_for_sudo_goes_to_it_and_nowhere_else() {
        let mut app = App::detached();
        app.input.set("draft".to_string());
        let (request, mut answer) = asked("sudo -A ls");
        app.ask_password(request);
        for c in "hunter3".chars() {
            app.on_key(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.on_key(key(KeyCode::Backspace, KeyModifiers::NONE));
        app.on_paste("2\nnext line");
        assert_eq!(app.input.value(), "draft", "the prompt box never sees it");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let sent = answer.try_recv().unwrap().unwrap();
        assert_eq!(sent.expose(), "hunter2");
        assert!(app.passwords.is_empty() && app.typed.is_empty());
    }

    #[test]
    fn esc_refuses_and_the_next_question_starts_empty() {
        let mut app = App::detached();
        let (first, mut refused) = asked("sudo -A one");
        let (second, mut given) = asked("sudo -A two");
        app.ask_password(first);
        app.ask_password(second);
        app.on_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
        app.on_key(key(KeyCode::Esc, KeyModifiers::NONE));
        assert!(refused.try_recv().unwrap().is_none());
        assert_eq!(app.passwords.front().unwrap().command, "sudo -A two");
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(given.try_recv().unwrap().unwrap().expose(), "");
    }

    #[test]
    fn a_question_whose_sudo_went_away_is_dropped_on_the_tick() {
        let mut app = App::detached();
        let (request, answer) = asked("sudo -A ls");
        app.ask_password(request);
        app.on_key(key(KeyCode::Char('x'), KeyModifiers::NONE));
        drop(answer);
        assert!(app.tick());
        assert!(app.passwords.is_empty() && app.typed.is_empty());
    }
}
