//! Client application state and key handling. Pure: no I/O. Messages for the daemon are
//! queued in `outbox` and flushed by the event loop, which makes this easy to unit-test.

mod factory;
pub mod hub;
mod settings;

pub use factory::{AnswerSel, BoardFocus, BoardUi, IntakeUi, NoteKind, RunUi, TIMELINE_ZOOMS};
pub use hub::{AgentView, HubFocus, HubUi};
pub use settings::SettingsUi;

use super::input::{encode_key, encode_paste, encode_wheel};
use super::keymap::{Action, Ctx, KeySeq, KeySpec, Keymap, Lookup};
use super::palette::{Palette, PaletteItem};
use super::runs::{self, RunScreen};
use super::sidebar::{self, Row, Sel};
use super::sync::SyncTracker;
use super::widgets::{BranchChooser, Picker, PickerOutcome, TextArea, TextInput};
use crate::config::Config;
use crate::factory::{PrDraft, Run, RunReviewer, Target};
pub use crate::model::NewKind;
use crate::model::{
    AppState, FactoryUi, Id, NewDefaults, Pane, PaneKind, Project, RecentRef, Session, Status,
    UiState, keyword_slug,
};
use crate::protocol::{ClientMsg, NewPane, ReviewTool, ServerMsg};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroU16;
use std::time::{Duration, Instant};

pub const SCROLLBACK: usize = 5000;
/// Lines scrolled per mouse-wheel tick.
const WHEEL_LINES: usize = 3;
/// Columns the sidebar grows/shrinks per resize key.
const SIDEBAR_STEP: u16 = 2;
/// Recently used entries kept (more than the sidebar shows, so hidden ones don't leave the
/// "Recent" group short).
const RECENT_KEEP: usize = 20;
const UI_DEBOUNCE: Duration = Duration::from_millis(400);
const NOTICE_TTL: Duration = Duration::from_secs(5);
const ERROR_TTL: Duration = Duration::from_secs(10);
const DIFF_CMD: &str = "git -c color.ui=always diff | less -R\n";
/// Leader used when the configured one does not parse.
const DEFAULT_LEADER: &str = "ctrl-space";

/// What the main area shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    /// A session's panes (manual session, or a run pane attached from a run screen).
    Pane,
    Board,
    Run,
    Intake,
    Gate,
    /// A hub session's overview.
    Hub,
    /// Agent plan usage (session and weekly limits).
    Usage,
    /// Editable settings from `config.toml`.
    Settings,
}

impl Screen {
    pub fn ctx(self) -> Ctx {
        match self {
            Screen::Pane => Ctx::Session,
            Screen::Board => Ctx::Board,
            Screen::Run => Ctx::Run,
            Screen::Intake => Ctx::Intake,
            Screen::Gate => Ctx::Gate,
            Screen::Hub => Ctx::Hub,
            Screen::Usage => Ctx::Usage,
            Screen::Settings => Ctx::Settings,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProjectChoice {
    Existing(Id),
    /// A folder under `projects_dirs` that isn't a project yet; added on pick.
    Discovered(std::path::PathBuf),
}

/// Page of the New dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewPage {
    /// Pick the project.
    Project,
    /// Everything else, on one page.
    Form,
}

/// A row of the New dialog's form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewField {
    Project,
    Kind,
    // Normal session.
    Title,
    Worktree,
    Branch,
    Agent,
    // Builder request.
    Workspace,
    Target,
    Review,
    Reviewer,
    /// Whether review findings go back to the workers automatically or after approval.
    FollowUps,
    Request,
}

/// The New dialog: a project page, then one form for a normal session or a builder request.
#[derive(Clone, Debug)]
pub struct NewModal {
    pub page: NewPage,
    pub projects: Picker<ProjectChoice>,
    /// Set once a project is picked.
    pub project_id: Option<Id>,
    pub focus: NewField,
    pub kind: NewKind,
    /// The project folder is a git repository.
    pub is_git: bool,
    /// The project's folder name.
    pub folder: String,
    /// The branch checked out in the project folder (None: detached or unknown).
    pub checked_out: Option<String>,
    /// The base branch a run in this project lands on.
    pub base: String,
    // Normal session.
    pub title: TextInput,
    /// Create a worktree (only applies in a git repository).
    pub worktree: bool,
    pub branch: BranchChooser,
    pub agents: Vec<String>,
    /// Index into `agents`.
    pub agent: usize,
    // Builder request.
    /// Work straight in the project folder (only when a branch is checked out there).
    pub in_place: bool,
    /// Where the work lands when not in place.
    pub target: Target,
    pub skip_review: bool,
    /// Who reviews (only asked when review is on).
    pub reviewer: RunReviewer,
    /// The user approves each round of review findings before the workers get them.
    pub approve_findings: bool,
    pub request: TextArea,
    /// Opened with New twice: a normal session in the projects base dir.
    pub quick: bool,
}

impl NewModal {
    /// The rows of the form, in order (hidden rows left out).
    pub fn fields(&self) -> Vec<NewField> {
        use NewField::*;
        let mut v = vec![Project, Kind];
        match self.kind {
            // A hub is a session with a different agent role: same fields.
            NewKind::Normal | NewKind::Hub => {
                v.push(Title);
                if self.is_git {
                    v.push(Worktree);
                    if self.worktree {
                        v.push(Branch);
                    }
                }
                v.push(Agent);
            }
            NewKind::Builder if self.is_git => {
                if self.checked_out.is_some() {
                    v.push(Workspace);
                }
                if !self.in_place() {
                    v.push(Target);
                }
                v.push(Review);
                if !self.skip_review {
                    v.push(Reviewer);
                    v.push(FollowUps);
                }
                v.push(Request);
            }
            NewKind::Builder => {}
        }
        v
    }

    /// Work in place (only possible when a branch is checked out).
    pub fn in_place(&self) -> bool {
        self.in_place && self.checked_out.is_some()
    }

    /// Where the run lands: in place it is always a commit on the checked-out branch.
    pub fn effective_target(&self) -> Target {
        if self.in_place() {
            Target::LocalMerge
        } else {
            self.target
        }
    }

    /// The worktree setting that applies (never in a folder that isn't a git repository).
    pub fn effective_worktree(&self) -> bool {
        self.is_git && self.worktree
    }

    pub fn agent_name(&self) -> Option<&str> {
        self.agents.get(self.agent).map(String::as_str)
    }

    fn move_focus(&mut self, forward: bool) {
        let f = self.fields();
        let i = f.iter().position(|x| *x == self.focus).unwrap_or(0);
        let n = f.len();
        self.focus = if forward {
            f[(i + 1) % n]
        } else {
            f[(i + n - 1) % n]
        };
    }

    /// The branch follows the title until a branch name is typed.
    fn title_changed(&mut self) {
        let t = self.title.value();
        self.branch.default = if t.trim().is_empty() {
            String::new()
        } else {
            format!("mimir/{}", keyword_slug(&t))
        };
    }

    /// Change a choice row (`forward`: → / space, else ←). Returns false if `focus` isn't one.
    fn cycle(&mut self, forward: bool) -> bool {
        match self.focus {
            NewField::Kind => {
                self.kind = match (self.kind, forward) {
                    (NewKind::Normal, true) | (NewKind::Builder, false) => NewKind::Hub,
                    (NewKind::Hub, true) | (NewKind::Normal, false) => NewKind::Builder,
                    (NewKind::Builder, true) | (NewKind::Hub, false) => NewKind::Normal,
                }
            }
            NewField::Worktree => self.worktree = !self.worktree,
            NewField::Agent => {
                let n = self.agents.len();
                if n > 0 {
                    self.agent = if forward {
                        (self.agent + 1) % n
                    } else {
                        (self.agent + n - 1) % n
                    };
                }
            }
            NewField::Workspace => self.in_place = !self.in_place,
            NewField::Target => {
                self.target = match self.target {
                    Target::Pr => Target::LocalMerge,
                    Target::LocalMerge => Target::Pr,
                }
            }
            NewField::Review => self.skip_review = !self.skip_review,
            NewField::Reviewer => {
                self.reviewer = match self.reviewer {
                    RunReviewer::Builtin => RunReviewer::Syna,
                    RunReviewer::Syna => RunReviewer::Builtin,
                }
            }
            NewField::FollowUps => self.approve_findings = !self.approve_findings,
            _ => return false,
        }
        true
    }

    /// The choices to remember for this project.
    pub fn defaults(&self) -> NewDefaults {
        NewDefaults {
            kind: self.kind,
            worktree: self.worktree,
            agent: self.agent_name().map(str::to_string),
            in_place: self.in_place,
            target: Some(self.target),
            skip_review: self.skip_review,
            reviewer: Some(self.reviewer),
            approve_findings: Some(self.approve_findings),
        }
    }

    /// Paste into the focused text field or the project filter (only the request keeps
    /// newlines).
    pub fn paste(&mut self, text: &str) {
        let line = text.replace(['\n', '\r'], " ");
        match (self.page, self.focus) {
            (NewPage::Project, _) => self.projects.paste(&line),
            (_, NewField::Title) => {
                self.title.insert_str(&line);
                self.title_changed();
            }
            (_, NewField::Branch) => self.branch.paste(&line),
            (_, NewField::Request) => self.request.insert_str(text),
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConfirmAction {
    ClosePane(Id),
    /// First archive step; asks about the worktree next if there is one.
    ArchiveAsk(Id),
    Archive {
        session_id: Id,
        remove_worktree: bool,
    },
    Quit,
    ShutdownAndQuit,
    CompactAll,
    AbortRun(Id),
    RejectIntake(Id),
    DiscardRun(Id),
    ArchiveRun(Id),
    MakeHub {
        session_id: Id,
        pane_id: Id,
    },
    CloseChild {
        session_id: Id,
        child_id: Id,
    },
}

#[derive(Clone, Debug)]
pub struct Confirm {
    pub prompt: String,
    pub yes: ConfirmAction,
    /// What `n` does (None: just close).
    pub no: Option<ConfirmAction>,
    /// What Enter means.
    pub default_yes: bool,
}

#[derive(Clone, Debug)]
pub enum Modal {
    /// The run's plan (tasks with status, worker, files, detail); read-only, scrollable.
    Plan {
        run_id: Id,
        scroll: usize,
    },
    /// New session or builder request: a project page, then one form.
    New(Box<NewModal>),
    NewPane {
        session_id: Id,
        picker: Picker<NewPane>,
    },
    Switcher(Picker<Id>),
    Palette(Palette),
    Confirm(Confirm),
    /// Key help; typing filters it.
    Help {
        scroll: u16,
        query: TextInput,
    },
    /// A scrollable read-only text (e.g. a diff).
    Text {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
    /// A built-in subagent's transcript (or a closed child's result), read-only.
    AgentView(AgentView),
    /// Type a message into one of a run's agent panes.
    Message {
        run_id: Id,
        pane_id: Id,
        target: String,
        input: TextArea,
    },
    /// Answer a question an agent asked (`options` expand a single typed letter).
    Answer {
        run_id: Id,
        pane_id: Id,
        agent: String,
        question: String,
        options: Vec<String>,
        input: TextInput,
    },
    /// A multi-line note: send-back reason or a note for the PR body.
    Note {
        run_id: Id,
        kind: NoteKind,
        input: TextArea,
    },
    /// Edit the PR title and body at the gate.
    EditPr {
        run_id: Id,
        title: TextInput,
        body: TextArea,
        body_focus: bool,
    },
    /// Escalated run: extra round, to the gate anyway, or abort.
    Escalation {
        run_id: Id,
    },
    /// The orchestrator's follow-up plan: confirm (new worker round) or decline.
    FollowUp {
        run_id: Id,
    },
    /// Choose which of a round's review findings go back to the workers (true: act).
    ApproveFindings {
        run_id: Id,
        items: Vec<(Id, bool)>,
        cursor: usize,
        /// None: the list. Some(scroll): the full text of `items[cursor]`.
        detail: Option<u16>,
    },
    /// Pick which of several things a run waits on to respond to.
    Respond {
        run_id: Id,
        picker: Picker<factory::Pending>,
    },
    /// Change a run's options: review on/off, merge plan.
    RunOptions {
        run_id: Id,
        picker: Picker<RunOption>,
    },
}

/// One choice in the run options picker.
#[derive(Clone, Debug, PartialEq)]
pub enum RunOption {
    SkipReview(bool),
    ApproveFindings(bool),
    Target(crate::factory::Target),
}

/// A pane we asked the daemon to create; once it appears we switch to it.
#[derive(Clone, Debug)]
struct PendingPane {
    session_id: Id,
    known: Vec<Id>,
    input: Option<String>,
    /// Show it from the run screen (as `run_pane`) instead of selecting the session.
    for_run: bool,
}

/// The reviewers offered by the review picker (and at the end of the new-pane picker).
fn review_items() -> Vec<(String, NewPane)> {
    vec![
        (
            "built-in reviewer (claude)".to_string(),
            NewPane::Review(ReviewTool::Builtin),
        ),
        (
            "syna (two-reviewer debate)".to_string(),
            NewPane::Review(ReviewTool::Syna),
        ),
    ]
}

/// What a selection snaps to: single click + drag, double click, triple click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelUnit {
    Cell,
    Word,
    Line,
}

/// An inclusive (first, last) range of (row, col) cells in reading order.
pub type CellRange = ((u16, u16), (u16, u16));

/// A mouse text selection in the pane, as (row, col) of the visible screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    /// The unit (cell, word or line) under the initial click.
    pub anchor: CellRange,
    /// The unit under the mouse now (or where it was released).
    pub head: CellRange,
    pub unit: SelUnit,
    pub dragging: bool,
}

impl Selection {
    /// Inclusive (first, last) cells in reading order.
    pub fn bounds(&self) -> CellRange {
        (
            self.anchor.0.min(self.head.0),
            self.anchor.1.max(self.head.1),
        )
    }
}

/// Max time between clicks of a double/triple click.
const MULTI_CLICK: Duration = Duration::from_millis(400);

/// Characters that count as part of a word on double-click besides alphanumerics
/// (Kitty's default `select_by_word_characters`, so paths and URLs select whole).
const WORD_CHARS: &str = "@-./_~?&=%+#";

#[derive(Clone, Debug, PartialEq, Eq)]
enum CharClass {
    Word,
    Blank,
    Other(String),
}

/// The class of the glyph at (row, col); wide-char continuation cells belong to the
/// glyph before them.
fn char_class(screen: &vt100::Screen, row: u16, mut col: u16) -> CharClass {
    let Some(mut cell) = screen.cell(row, col) else {
        return CharClass::Blank;
    };
    while cell.is_wide_continuation() && col > 0 {
        col -= 1;
        match screen.cell(row, col) {
            Some(c) => cell = c,
            None => return CharClass::Blank,
        }
    }
    let s = cell.contents();
    let Some(ch) = s.chars().next() else {
        return CharClass::Blank;
    };
    if ch.is_whitespace() {
        CharClass::Blank
    } else if ch.is_alphanumeric() || WORD_CHARS.contains(ch) {
        CharClass::Word
    } else {
        CharClass::Other(s.to_string())
    }
}

/// The run of same-class cells around (row, col): a word, a run of blanks or of the
/// same punctuation.
fn word_range(screen: &vt100::Screen, (row, col): (u16, u16)) -> CellRange {
    let cols = screen.size().1.get();
    let class = char_class(screen, row, col);
    let mut first = col;
    while first > 0 && char_class(screen, row, first - 1) == class {
        first -= 1;
    }
    let mut last = col;
    while last + 1 < cols && char_class(screen, row, last + 1) == class {
        last += 1;
    }
    ((row, first), (row, last))
}

/// The whole visible line, up to its last non-blank cell.
fn line_range(screen: &vt100::Screen, row: u16) -> CellRange {
    let cols = screen.size().1.get();
    let last = (0..cols)
        .rev()
        .find(|&c| char_class(screen, row, c) != CharClass::Blank)
        .unwrap_or(0);
    ((row, 0), (row, last))
}

/// The selection unit containing `cell`.
fn unit_range(screen: &vt100::Screen, unit: SelUnit, cell: (u16, u16)) -> CellRange {
    match unit {
        SelUnit::Cell => (cell, cell),
        SelUnit::Word => word_range(screen, cell),
        SelUnit::Line => line_range(screen, cell.0),
    }
}

pub struct App {
    pub state: AppState,
    pub have_state: bool,
    pub sel: Option<Sel>,
    pub collapsed: HashSet<Id>,
    pub show_archived: bool,
    pub selected_pane: HashMap<Id, usize>,
    pub mode: Mode,
    pub modal: Option<Modal>,
    pub show_sidebar: bool,
    /// Sidebar text width in columns (resizable with keys or by dragging its border).
    pub sidebar_width: u16,
    /// The sidebar's border is being dragged with the mouse.
    pub sidebar_drag: bool,
    pub parser: vt100::Parser<SyncTracker>,
    pub attached: Option<Id>,
    pub scroll: usize,
    pub selection: Option<Selection>,
    /// The last left click in the pane (time, cell, click count) for double/triple clicks.
    last_click: Option<(Instant, (u16, u16), u8)>,
    /// Text to put on the clipboard; taken by the event loop.
    pub clipboard: Option<String>,
    pub notice: Option<Notice>,
    pub outbox: Vec<ClientMsg>,
    pub quit: bool,
    pub leader: KeySpec,
    pub keymap: Keymap,
    pub pending_keys: KeySeq,
    pub agent_names: Vec<String>,
    pub term_size: (u16, u16),
    /// (cols, rows) of the terminal area panes render into.
    pub pane_size: (u16, u16),
    pending_pane: Option<PendingPane>,
    pending_focus: Option<Id>,
    /// `ServerMsg::FocusRun` waiting for the run to show up.
    pending_run: Option<Id>,
    /// `mimir --focus <id>` (run, session or pane), applied once the first state arrives.
    pending_target: Option<Id>,
    /// A pane attached from a run screen or a hub's overview (shown with the pane view;
    /// esc returns).
    pub run_pane: Option<Id>,
    /// The sidebar selection whose hub overview or run page has the keys (hjkl move inside
    /// it). Compared with `sel`, so a focus left behind does nothing.
    pub page_focus: Option<Sel>,
    /// Overview state per hub session.
    pub hub_ui: HashMap<Id, HubUi>,
    pub run_ui: Option<RunUi>,
    pub intake_ui: Option<IntakeUi>,
    pub board: BoardUi,
    /// Factory view state (board view, filters, selected run); persisted via UpdateUi.
    pub factory: FactoryUi,
    /// Locally edited PR drafts (run id -> draft), sent with approve / draft.
    pub gate_drafts: HashMap<Id, PrDraft>,
    /// Config defaults for display.
    pub default_slots: u8,
    pub max_rounds: u8,
    /// The reviewer a new run uses unless the project remembers another.
    pub default_reviewer: RunReviewer,
    pub default_approve_findings: bool,
    pr_base: Option<String>,
    /// `[factory.projects.<name>] pr_base` overrides (project name -> branch).
    pr_base_overrides: HashMap<String, String>,
    /// Project ids known when we sent AddProject (to detect the new one), and the New
    /// dialog to reopen on its form for it.
    pending_project: Option<(Vec<Id>, Box<NewModal>)>,
    /// Last New dialog choices per project (persisted in `UiState::new_defaults`).
    pub new_defaults: HashMap<Id, NewDefaults>,
    /// Recently used sessions and runs, most recent first (persisted in `UiState::recent`;
    /// the sidebar's "Recent" group shows the first visible ones).
    pub recent: Vec<RecentRef>,
    /// Roots scanned for project folders in the new-session picker.
    projects_dirs: Vec<String>,
    /// The loaded config (what the settings page shows and edits).
    pub config: Config,
    /// The file the settings page writes (tests point it at a temp file).
    pub config_path: std::path::PathBuf,
    /// Settings page state.
    pub settings: SettingsUi,
    ui_dirty: Option<Instant>,
    /// Animation frame (advances every 100ms); drives spinners and pulses.
    pub frame: u64,
    /// When the app started (frame zero).
    started: Instant,
    /// Lines changed per sample interval, per (run, worker); newest last.
    pub activity: HashMap<(Id, Id), VecDeque<u16>>,
    /// Last seen `diff.0 + diff.1` per (run, worker), for computing deltas.
    activity_last: HashMap<(Id, Id), u32>,
    last_sample: Option<Instant>,
    /// The attached pane got output since the event loop last took this flag.
    pane_output: bool,
}

/// How often worker activity is sampled for the sparklines, and how many samples are kept.
pub const ACTIVITY_EVERY: Duration = Duration::from_secs(5);
pub const ACTIVITY_SAMPLES: usize = 32;

fn new_parser(cols: u16, rows: u16) -> vt100::Parser<SyncTracker> {
    let nz = |v: u16| NonZeroU16::new(v.max(1)).unwrap();
    vt100::Parser::new_with_callbacks(nz(rows), nz(cols), SCROLLBACK, SyncTracker::default())
}

pub fn pane_label(p: &Pane) -> String {
    if !p.title.is_empty() {
        return p.title.clone();
    }
    match &p.kind {
        PaneKind::Agent { agent, .. } => agent.clone(),
        PaneKind::Shell => "shell".into(),
    }
}

impl App {
    pub fn new(config: &Config, agent_names: Vec<String>) -> App {
        let mut app = App {
            state: AppState::default(),
            have_state: false,
            sel: None,
            collapsed: HashSet::new(),
            show_archived: false,
            selected_pane: HashMap::new(),
            mode: Mode::Normal,
            modal: None,
            show_sidebar: true,
            sidebar_width: super::ui::SIDEBAR_WIDTH,
            sidebar_drag: false,
            parser: new_parser(80, 24),
            attached: None,
            scroll: 0,
            selection: None,
            clipboard: None,
            notice: None,
            frame: 0,
            started: Instant::now(),
            activity: HashMap::new(),
            activity_last: HashMap::new(),
            last_sample: None,
            pane_output: false,
            outbox: vec![],
            quit: false,
            // Set from the config by `apply_config` below.
            leader: KeySpec::parse(DEFAULT_LEADER).unwrap(),
            keymap: Keymap::new(&HashMap::new()).0,
            pending_keys: vec![],
            agent_names,
            term_size: (80, 24),
            pane_size: (80, 24),
            pending_pane: None,
            last_click: None,
            pending_focus: None,
            pending_run: None,
            pending_target: None,
            run_pane: None,
            page_focus: None,
            run_ui: None,
            hub_ui: HashMap::new(),
            intake_ui: None,
            board: BoardUi::default(),
            factory: FactoryUi::default(),
            gate_drafts: HashMap::new(),
            default_slots: 0,
            max_rounds: 0,
            default_reviewer: RunReviewer::default(),
            default_approve_findings: false,
            pr_base: None,
            pr_base_overrides: HashMap::new(),
            pending_project: None,
            new_defaults: HashMap::new(),
            recent: vec![],
            ui_dirty: None,
            projects_dirs: vec![],
            config: config.clone(),
            config_path: crate::config::Paths::config_file(),
            settings: SettingsUi::default(),
        };
        app.apply_config(config);
        app
    }

    /// Take over a (re)loaded config: keymap, leader and the factory defaults shown in the
    /// UI. Keymap or leader problems are shown as an error notice.
    pub fn apply_config(&mut self, config: &Config) {
        let (keymap, warnings) = Keymap::new(&config.keys);
        let (leader, leader_warn) = match KeySpec::parse(&config.leader) {
            Some(k) => (k, None),
            None => (
                KeySpec::parse(DEFAULT_LEADER).unwrap(),
                Some(format!(
                    "invalid leader {:?}, using {DEFAULT_LEADER}",
                    config.leader
                )),
            ),
        };
        self.keymap = keymap;
        self.leader = leader;
        self.pending_keys.clear();
        self.default_slots = config.factory.worker_slots;
        self.max_rounds = config.factory.max_review_rounds;
        self.default_reviewer = config.factory.reviewer;
        self.default_approve_findings = config.factory.approve_findings;
        self.pr_base = config.factory.pr_base.clone();
        self.pr_base_overrides = config
            .factory
            .projects
            .iter()
            .filter_map(|(name, p)| Some((name.clone(), p.pr_base.clone()?)))
            .collect();
        self.projects_dirs = config.projects_dirs.clone();
        self.config = config.clone();
        let warnings: Vec<String> = warnings.into_iter().chain(leader_warn).collect();
        if !warnings.is_empty() {
            self.error(warnings.join("; "));
        }
    }

    // ---- queries ----

    pub fn rows(&self) -> Vec<Row> {
        sidebar::build_rows(
            &self.state,
            &self.collapsed,
            self.show_archived,
            &self.recent,
        )
    }

    /// The selected manual session.
    pub fn selected_session(&self) -> Option<&Session> {
        self.state.session(self.sel.as_ref()?.session_id()?)
    }

    /// The selected run (from its project row or the "Needs you" group).
    pub fn selected_run(&self) -> Option<&Run> {
        self.sel
            .as_ref()?
            .run_id()
            .and_then(|id| self.state.run(id))
    }

    /// The session backing the selected run.
    pub fn run_session(&self) -> Option<&Session> {
        let r = self.selected_run()?;
        match &r.session_id {
            Some(sid) => self.state.session(sid),
            None => self
                .state
                .sessions
                .iter()
                .find(|s| s.run_id.as_deref() == Some(r.id.as_str())),
        }
    }

    /// The selected session, if it is a hub.
    pub fn selected_hub(&self) -> Option<&Session> {
        self.selected_session().filter(|s| s.hub.is_some())
    }

    /// The session whose panes the pane view shows: the selected manual session, or the
    /// selected run's session or hub while one of its panes is attached.
    pub fn view_session(&self) -> Option<&Session> {
        if self.run_pane.is_some() {
            self.run_session().or_else(|| self.selected_hub())
        } else {
            self.selected_session()
        }
    }

    /// What the main area shows.
    pub fn screen(&self) -> Screen {
        match &self.sel {
            Some(Sel::Usage) => Screen::Usage,
            Some(Sel::Settings) => Screen::Settings,
            Some(Sel::Board) => Screen::Board,
            Some(s) if s.run_id().is_some() && self.run_pane.is_some() => Screen::Pane,
            Some(s) if s.run_id().is_some() => {
                match s
                    .run_id()
                    .and_then(|id| self.state.run(id))
                    .map(runs::screen_for)
                {
                    Some(RunScreen::Intake) => Screen::Intake,
                    Some(RunScreen::Gate) => Screen::Gate,
                    _ => Screen::Run,
                }
            }
            _ if self.run_pane.is_none() && self.selected_hub().is_some() => Screen::Hub,
            _ => Screen::Pane,
        }
    }

    /// The hub overview or run page has the keys (see `page_focus`).
    pub fn page_focused(&self) -> bool {
        matches!(self.screen(), Screen::Hub | Screen::Run)
            && self.page_focus.is_some()
            && self.page_focus == self.sel
    }

    /// A pane opened from a run page or a hub's overview is shown. It keeps the keys like
    /// a focused page: j/k stay off the sidebar, h on the first tab goes back.
    fn in_page_pane(&self) -> bool {
        self.screen() == Screen::Pane && self.run_pane.is_some()
    }

    /// The pane shown is a run's worker or a hub's child. It can be read and scrolled, but
    /// nothing is typed into it: only orchestrators are written to.
    pub fn watch_only(&self) -> bool {
        let (Some(s), Some(p)) = (self.view_session(), self.active_pane()) else {
            return false;
        };
        s.hub
            .as_ref()
            .is_some_and(|h| h.children.iter().any(|c| c.pane_id == p.id))
            || s.run_id
                .as_deref()
                .and_then(|id| self.state.run(id))
                .is_some_and(|r| r.workers.iter().any(|w| w.pane_id == p.id))
    }

    /// Start typing into the attached pane.
    fn enter_insert(&mut self) {
        if self.watch_only() {
            self.notice("Watch only: write to the orchestrator");
        } else {
            self.mode = Mode::Insert;
            self.set_scroll(0);
        }
    }

    /// The keys go somewhere other than the sidebar: a focused page or a pane opened from
    /// one, the board's content level or a pane being typed in.
    pub fn sidebar_away(&self) -> bool {
        self.page_focused()
            || self.in_page_pane()
            || self.mode == Mode::Insert
            || (self.screen() == Screen::Board && self.board.focus == BoardFocus::Content)
    }

    /// Give the keys to the hub overview or run page on screen.
    fn focus_page(&mut self) {
        if matches!(self.screen(), Screen::Hub | Screen::Run) {
            self.page_focus = self.sel.clone();
        }
    }

    /// j/k (and up/down) on a focused page.
    fn page_vertical(&mut self, down: bool) {
        match self.screen() {
            Screen::Hub => {
                self.hub_move(if down { hub::Dir::Down } else { hub::Dir::Up });
            }
            Screen::Run => self.factory_action(if down {
                Action::RunNextFinding
            } else {
                Action::RunPrevFinding
            }),
            _ => {}
        }
    }

    pub fn selected_project(&self) -> Option<&Project> {
        let pid = match self.sel.as_ref().map(Sel::canonical) {
            Some(Sel::Project(id)) => id,
            Some(Sel::Session(id)) => self.state.session(&id)?.project_id.clone(),
            Some(Sel::Run(id) | Sel::Inbox(id)) => self.state.run(&id)?.project_id.clone(),
            Some(Sel::Board) => self.factory.project_filter.clone()?,
            Some(Sel::Usage | Sel::Settings | Sel::Recent(_)) | None => return None,
        };
        self.state.project(&pid)
    }

    pub fn active_pane_index(&self, s: &Session) -> usize {
        if let Some(rp) = &self.run_pane
            && let Some(i) = s.panes.iter().position(|p| &p.id == rp)
        {
            return i;
        }
        self.selected_pane
            .get(&s.id)
            .copied()
            .unwrap_or(0)
            .min(s.panes.len().saturating_sub(1))
    }

    pub fn active_pane(&self) -> Option<&Pane> {
        // A hub's overview shows no pane, so nothing there is attached or typed into.
        if self.screen() == Screen::Hub {
            return None;
        }
        let s = self.view_session()?;
        s.panes.get(self.active_pane_index(s))
    }

    /// Show pane `idx` of the viewed session.
    fn set_active_pane(&mut self, idx: usize) {
        let Some(s) = self.view_session() else { return };
        let Some(p) = s.panes.get(idx) else { return };
        if self.run_pane.is_some() {
            self.run_pane = Some(p.id.clone());
        } else {
            let sid = s.id.clone();
            self.selected_pane.insert(sid, idx);
        }
        self.after_select();
    }

    /// Move the sidebar cursor; leaving a run detaches its pane view.
    fn set_sel(&mut self, s: Sel) {
        if self.sel.as_ref() != Some(&s) {
            self.run_pane = None;
            self.page_focus = None;
            if s == Sel::Usage {
                // Opening the usage view asks for fresh numbers.
                self.send(ClientMsg::RefreshUsage);
            }
            if s == Sel::Settings {
                // Back/esc returns here.
                self.settings.prev = self.sel.clone();
                self.settings.editing = None;
                self.settings.error = None;
            }
        }
        if s != Sel::Board {
            self.board.focus = BoardFocus::Sidebar;
        }
        self.board.resume = false;
        if let Sel::Session(id) | Sel::Run(id) = &s {
            let pid = match &s {
                Sel::Session(_) => self.state.session(id).map(|x| x.project_id.clone()),
                _ => self.state.run(id).map(|x| x.project_id.clone()),
            };
            if let Some(pid) = pid {
                self.collapsed.remove(&pid);
            }
        }
        self.sel = Some(s);
        self.after_select();
    }

    pub fn ui_state(&self) -> UiState {
        let mut collapsed: Vec<Id> = self.collapsed.iter().cloned().collect();
        collapsed.sort();
        UiState {
            selected_session: match self.sel.as_ref().and_then(Sel::session_id) {
                Some(id) => Some(id.clone()),
                None => self.state.ui.selected_session.clone(),
            },
            selected_pane: self.selected_pane.clone(),
            collapsed,
            show_archived: self.show_archived,
            new_defaults: self.new_defaults.clone(),
            recent: self
                .recent
                .iter()
                .filter(|r| match r {
                    RecentRef::Session(id) => self.state.session(id).is_some(),
                    RecentRef::Run(id) => self.state.run(id).is_some(),
                })
                .take(RECENT_KEEP)
                .cloned()
                .collect(),
            sidebar_width: (self.sidebar_width != super::ui::SIDEBAR_WIDTH)
                .then_some(self.sidebar_width),
            factory: FactoryUi {
                selected_run: match &self.sel {
                    Some(s) => s.run_id().cloned(),
                    None => self.factory.selected_run.clone(),
                },
                ..self.factory.clone()
            },
        }
    }

    // ---- notices / bookkeeping ----

    pub fn notice(&mut self, s: impl Into<String>) {
        self.notice = Some(Notice {
            text: s.into(),
            error: false,
            at: Instant::now(),
        });
    }

    pub fn error(&mut self, s: impl Into<String>) {
        self.notice = Some(Notice {
            text: s.into(),
            error: true,
            at: Instant::now(),
        });
    }

    fn send(&mut self, m: ClientMsg) {
        self.outbox.push(m);
    }

    fn mark_ui_dirty(&mut self) {
        if self.have_state {
            self.ui_dirty = Some(Instant::now());
        }
    }

    /// Move `r` to the front of the recently used list. Only explicit use (typing into a
    /// pane, jumping to an item) calls this, never cursor moves, so the sidebar's "Recent"
    /// group doesn't reorder under the cursor.
    fn touch_recent(&mut self, r: RecentRef) {
        if self.recent.first() == Some(&r) {
            return;
        }
        self.recent.retain(|x| *x != r);
        self.recent.insert(0, r);
        self.recent.truncate(RECENT_KEEP);
        self.mark_ui_dirty();
    }

    /// The recent entry for a session: its run when it backs a known run.
    fn recent_for_session(&self, sid: &str) -> Option<RecentRef> {
        let s = self.state.session(sid)?;
        Some(
            match s.run_id.as_ref().filter(|r| self.state.run(r).is_some()) {
                Some(rid) => RecentRef::Run(rid.clone()),
                None => RecentRef::Session(s.id.clone()),
            },
        )
    }

    /// What typing into the attached pane counts as using: the session (or run) owning
    /// that pane, else the selected one.
    fn current_recent(&self) -> Option<RecentRef> {
        let owner = self.attached.as_ref().and_then(|pid| {
            self.state
                .sessions
                .iter()
                .find(|s| s.panes.iter().any(|p| &p.id == pid))
        });
        if let Some(s) = owner {
            return self.recent_for_session(&s.id);
        }
        let sel = self.sel.as_ref()?;
        if let Some(rid) = sel.run_id() {
            return Some(RecentRef::Run(rid.clone()));
        }
        self.recent_for_session(sel.session_id()?)
    }

    /// Periodic housekeeping: expire notices, flush debounced UI state.
    pub fn tick(&mut self, now: Instant) {
        self.frame = (now.saturating_duration_since(self.started).as_millis() / 100) as u64;
        if self
            .last_sample
            .is_none_or(|t| now.duration_since(t) >= ACTIVITY_EVERY)
        {
            self.last_sample = Some(now);
            self.sample_activity();
        }
        self.poll_subagent(now);
        if let Some(n) = &self.notice {
            let ttl = if n.error { ERROR_TTL } else { NOTICE_TTL };
            if now.duration_since(n.at) > ttl {
                self.notice = None;
            }
        }
        if self
            .ui_dirty
            .is_some_and(|t| now.duration_since(t) >= UI_DEBOUNCE)
        {
            self.flush_ui();
        }
    }

    /// Record one activity sample (lines changed since the last sample) per live worker,
    /// and drop history of workers that are gone.
    pub fn sample_activity(&mut self) {
        let mut live = HashSet::new();
        for r in &self.state.runs {
            for w in &r.workers {
                let key = (r.id.clone(), w.id.clone());
                let total = w.diff.0 + w.diff.1;
                // The first sight of a worker only sets the baseline.
                let delta = match self.activity_last.insert(key.clone(), total) {
                    Some(prev) => total.abs_diff(prev).min(u16::MAX as u32) as u16,
                    None => 0,
                };
                let h = self.activity.entry(key.clone()).or_default();
                h.push_back(delta);
                while h.len() > ACTIVITY_SAMPLES {
                    h.pop_front();
                }
                live.insert(key);
            }
        }
        self.activity.retain(|k, _| live.contains(k));
        self.activity_last.retain(|k, _| live.contains(k));
    }

    /// Activity history of a worker (empty if none yet).
    pub fn worker_activity(&self, run_id: &str, worker_id: &str) -> Vec<u16> {
        self.activity
            .get(&(run_id.to_string(), worker_id.to_string()))
            .map(|h| h.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Is anything on screen animated (so the event loop should redraw more often)?
    pub fn animating(&self) -> bool {
        self.notice.is_some()
            || self.state.runs.iter().any(|r| {
                r.needs_you()
                    || crate::theme::run_active(r)
                    || r.checks
                        .iter()
                        .any(|c| c.state == crate::factory::CheckState::Running)
            })
            || self
                .state
                .sessions
                .iter()
                .flat_map(|s| &s.panes)
                .any(|p| matches!(p.status, Status::Working | Status::Waiting))
            || self.state.sessions.iter().any(hub::subagents_running)
    }

    /// Time-to-live of the current notice.
    pub fn notice_ttl(&self) -> Option<Duration> {
        self.notice
            .as_ref()
            .map(|n| if n.error { ERROR_TTL } else { NOTICE_TTL })
    }

    pub fn flush_ui(&mut self) {
        if self.ui_dirty.take().is_some() {
            let ui = self.ui_state();
            self.state.ui = ui.clone();
            self.send(ClientMsg::UpdateUi(ui));
        }
    }

    /// Update the known terminal size; sends Resize when the pane area changes.
    pub fn set_term_size(&mut self, cols: u16, rows: u16) {
        self.term_size = (cols, rows);
        if let Some(Modal::AgentView(v)) = &mut self.modal {
            v.resize((cols, rows));
        }
        let area = ratatui::layout::Rect::new(0, 0, cols, rows);
        let term = super::ui::layout(area, self.sidebar_layout_width()).term;
        let size = (term.width.max(1), term.height.max(1));
        if size != self.pane_size {
            self.pane_size = size;
            self.selection = None;
            self.parser.screen_mut().set_size(
                NonZeroU16::new(size.1).unwrap(),
                NonZeroU16::new(size.0).unwrap(),
            );
            self.send(ClientMsg::Resize {
                cols: size.0,
                rows: size.1,
            });
        }
    }

    /// The sidebar width to lay out with (None = hidden).
    pub fn sidebar_layout_width(&self) -> Option<u16> {
        self.show_sidebar.then_some(self.sidebar_width)
    }

    /// Set the sidebar width (clamped to the terminal), showing the sidebar, and
    /// resize the pane to match.
    fn set_sidebar_width(&mut self, width: u16) {
        let (c, r) = self.term_size;
        self.sidebar_width = super::ui::clamp_sidebar_width(width, c);
        self.show_sidebar = true;
        self.set_term_size(c, r);
    }

    /// Attach to the active pane of the selected session if not already attached.
    fn sync_attach(&mut self) {
        let want = self.active_pane().map(|p| p.id.clone());
        if want != self.attached {
            self.attached = want.clone();
            self.selection = None;
            self.parser = new_parser(self.pane_size.0, self.pane_size.1);
            self.scroll = 0;
            if let Some(pane_id) = want {
                self.send(ClientMsg::Attach { pane_id });
            } else if self.screen() == Screen::Hub {
                self.send(ClientMsg::Detach);
            }
        }
        if self.mode == Mode::Insert && (self.attached.is_none() || self.watch_only()) {
            self.mode = Mode::Normal;
        }
    }

    fn after_select(&mut self) {
        self.sync_attach();
        self.mark_ui_dirty();
    }

    fn select_session(&mut self, id: &str) {
        let Some(s) = self.state.session(id) else {
            return;
        };
        // A run's session is shown as the run.
        if let Some(rid) = s.run_id.clone().filter(|r| self.state.run(r).is_some()) {
            self.touch_recent(RecentRef::Run(rid.clone()));
            return self.set_sel(Sel::Run(rid));
        }
        if s.archived && !self.show_archived {
            self.show_archived = true;
        }
        self.touch_recent(RecentRef::Session(id.to_string()));
        // A hub opens on its overview.
        self.run_pane = None;
        self.set_sel(Sel::Session(id.to_string()));
    }

    /// Make sure the selection points at a visible row.
    fn reconcile_selection(&mut self, prev_rows: Option<&[Row]>) {
        let rows = self.rows();
        // The settings page has no row but is always valid.
        let visible = |s: &Sel| *s == Sel::Settings || sidebar::row_index(&rows, s).is_some();
        let valid = self.sel.as_ref().is_some_and(visible);
        if !valid {
            let collapsed_header = |pid: &Id| {
                self.collapsed
                    .contains(pid)
                    .then(|| Sel::Project(pid.clone()))
            };
            // A "Recent" row that dropped out of the group: the same item's main row.
            let canonical = self
                .sel
                .as_ref()
                .filter(|s| matches!(s, Sel::Recent(_)))
                .map(Sel::canonical)
                .filter(visible);
            let fallback = match self.sel.as_ref().map(Sel::canonical).as_ref() {
                Some(_) if canonical.is_some() => canonical,
                Some(Sel::Session(id)) => self
                    .state
                    .session(id)
                    .and_then(|s| collapsed_header(&s.project_id)),
                Some(Sel::Inbox(id)) => Some(Sel::Run(id.clone())).filter(visible).or_else(|| {
                    self.state
                        .run(id)
                        .and_then(|r| collapsed_header(&r.project_id))
                }),
                Some(Sel::Run(id)) => self
                    .state
                    .run(id)
                    .and_then(|r| collapsed_header(&r.project_id)),
                _ => None,
            };
            // The selected row vanished (archived, hidden): its nearest neighbour.
            let neighbour = || {
                let prev = prev_rows?;
                let idx = sidebar::row_index(prev, self.sel.as_ref()?)?;
                sidebar::nearest_sel(prev, idx, &rows)
            };
            let next = fallback
                .or_else(neighbour)
                // A run that just finished (and is hidden now): back to the board.
                .or_else(|| {
                    matches!(self.sel, Some(Sel::Run(_) | Sel::Recent(RecentRef::Run(_))))
                        .then_some(Sel::Board)
                        .filter(visible)
                })
                .or_else(|| sidebar::default_sel(&rows));
            if next.as_ref().and_then(Sel::run_id) != self.sel.as_ref().and_then(Sel::run_id) {
                self.run_pane = None;
            }
            self.sel = next;
        }
        // The attached run or hub pane went away (e.g. workers are stopped at the gate).
        if let Some(rp) = &self.run_pane
            && !self
                .view_session()
                .is_some_and(|s| s.panes.iter().any(|p| &p.id == rp))
        {
            self.run_pane = None;
        }
        self.sync_attach();
    }

    // ---- server messages ----

    /// Whether the attached pane got output (or a snapshot) since the last call; clears
    /// the flag. The event loop uses it to coalesce output bursts into one frame.
    pub fn take_pane_output(&mut self) -> bool {
        std::mem::take(&mut self.pane_output)
    }

    /// While the attached pane is inside a synchronized update (DEC mode 2026) that
    /// started less than [`crate::sync::SYNC_CAP`] ago, the time drawing may resume at.
    pub fn pane_sync_pending(&self, now: Instant) -> Option<Instant> {
        self.parser
            .callbacks()
            .deadline()
            .filter(|&deadline| deadline > now)
    }

    pub fn handle_server(&mut self, msg: ServerMsg) {
        match msg {
            ServerMsg::State(st) => self.on_state(st),
            ServerMsg::Snapshot { pane_id, data } => {
                if self.attached.as_deref() == Some(pane_id.as_str()) {
                    self.parser = new_parser(self.pane_size.0, self.pane_size.1);
                    self.parser.process(&data);
                    self.scroll = 0;
                    self.pane_output = true;
                }
            }
            ServerMsg::Output { pane_id, data } => {
                if self.attached.as_deref() == Some(pane_id.as_str()) {
                    self.parser.process(&data);
                    self.pane_output = true;
                }
            }
            ServerMsg::Focus { session_id } => {
                self.pending_focus = Some(session_id);
                self.apply_pending_focus();
            }
            ServerMsg::FocusRun { run_id } => {
                self.pending_run = Some(run_id);
                self.apply_pending_run();
            }
            ServerMsg::Error(e) => {
                self.subagent_error();
                self.error(e)
            }
            ServerMsg::SubagentText {
                session_id,
                agent_id,
                from,
                offset,
                lines,
            } => self.on_subagent_text(&session_id, &agent_id, from, offset, lines),
            ServerMsg::Notice(n) => self.notice(n),
        }
    }

    fn on_state(&mut self, st: AppState) {
        let first = !self.have_state;
        let prev_rows = self.have_state.then(|| self.rows());
        self.state = st;
        if first {
            self.have_state = true;
            let ui = self.state.ui.clone();
            self.collapsed = ui.collapsed.into_iter().collect();
            self.show_archived = ui.show_archived;
            self.selected_pane = ui.selected_pane;
            self.new_defaults = ui.new_defaults;
            self.recent = ui.recent;
            self.factory = ui.factory.clone();
            if let Some(w) = ui.sidebar_width {
                self.sidebar_width = w.max(super::ui::SIDEBAR_MIN_WIDTH);
                let (c, r) = self.term_size;
                self.set_term_size(c, r);
            }
            self.sel = match ui
                .factory
                .selected_run
                .filter(|id| self.state.run(id).is_some())
            {
                Some(id) => Some(Sel::Run(id)),
                None => ui.selected_session.map(Sel::Session),
            };
        }
        // Clamp pane indices.
        let sessions: Vec<(Id, usize)> = self
            .state
            .sessions
            .iter()
            .map(|s| (s.id.clone(), s.panes.len()))
            .collect();
        self.selected_pane
            .retain(|id, _| sessions.iter().any(|(s, _)| s == id));
        for (id, n) in &sessions {
            if let Some(i) = self.selected_pane.get_mut(id) {
                *i = (*i).min(n.saturating_sub(1));
            }
        }
        self.apply_pending_pane();
        self.apply_pending_project();
        self.reconcile_selection(prev_rows.as_deref());
        self.apply_pending_focus();
        self.apply_pending_run();
        self.apply_pending_target();
    }

    fn apply_pending_pane(&mut self) {
        let Some(p) = self.pending_pane.clone() else {
            return;
        };
        let Some(s) = self.state.session(&p.session_id) else {
            self.pending_pane = None;
            return;
        };
        if let Some((idx, pane)) = s
            .panes
            .iter()
            .enumerate()
            .find(|(_, x)| !p.known.contains(&x.id))
        {
            let pane_id = pane.id.clone();
            self.pending_pane = None;
            if p.for_run {
                // Only if the user is still on that run.
                if self.run_session().is_some_and(|rs| rs.id == p.session_id) {
                    self.run_pane = Some(pane_id.clone());
                    self.sync_attach();
                }
                if let Some(input) = p.input {
                    self.send(ClientMsg::Input {
                        pane_id,
                        data: input.into_bytes(),
                    });
                }
                return;
            }
            if s.hub.is_some() {
                self.run_pane = Some(pane_id.clone());
            }
            self.selected_pane.insert(p.session_id.clone(), idx);
            self.sel = Some(Sel::Session(p.session_id.clone()));
            self.collapsed.remove(&s.project_id.clone());
            if let Some(r) = self.recent_for_session(&p.session_id) {
                self.touch_recent(r);
            }
            if let Some(input) = p.input {
                self.send(ClientMsg::Input {
                    pane_id,
                    data: input.into_bytes(),
                });
            }
            self.mark_ui_dirty();
        }
    }

    /// Remember the current projects, so the one an AddProject creates can be picked up.
    pub(crate) fn expect_new_project(&mut self, m: Box<NewModal>) {
        self.pending_project = Some((
            self.state.projects.iter().map(|p| p.id.clone()).collect(),
            m,
        ));
    }

    fn apply_pending_project(&mut self) {
        let Some((known, _)) = &self.pending_project else {
            return;
        };
        if let Some(p) = self.state.projects.iter().find(|p| !known.contains(&p.id)) {
            let pid = p.id.clone();
            let Some((_, mut m)) = self.pending_project.take() else {
                return;
            };
            if self.modal.is_some() {
                return;
            }
            self.choose_new_project(&mut m, &pid);
            self.modal = Some(Modal::New(m));
        }
    }

    fn apply_pending_focus(&mut self) {
        let Some(id) = self.pending_focus.clone() else {
            return;
        };
        if self.state.session(&id).is_some() {
            self.pending_focus = None;
            self.modal = None;
            self.select_session(&id);
            if self.attached.is_some() && !self.watch_only() {
                self.mode = Mode::Insert;
            }
        }
    }

    // ---- input ----

    pub fn handle_paste(&mut self, text: &str) {
        if self.modal.is_none()
            && self.mode == Mode::Normal
            && let Some(ed) = self.intake_ui.as_mut().and_then(|i| i.editing.as_mut())
        {
            ed.insert_str(&text.replace(['\n', '\r'], " "));
            return;
        }
        if self.modal.is_none()
            && self.mode == Mode::Normal
            && self.screen() == Screen::Settings
            && let Some(ed) = self.settings.editing.as_mut()
        {
            ed.insert_str(&text.replace(['\n', '\r'], " "));
            return;
        }
        match (&mut self.modal, self.mode) {
            (Some(m), _) => {
                // Multi-line editors keep newlines.
                match m {
                    Modal::New(nm) => return nm.paste(text),
                    Modal::Note { input, .. } | Modal::Message { input, .. } => {
                        return input.insert_str(text);
                    }
                    Modal::EditPr {
                        body,
                        body_focus: true,
                        ..
                    } => return body.insert_str(text),
                    _ => {}
                }
                let text = text.replace(['\n', '\r'], " ");
                match m {
                    Modal::Switcher(p) => p.paste(&text),
                    Modal::Palette(p) => p.paste(&text),
                    Modal::Answer { input, .. } => input.insert_str(&text),
                    Modal::EditPr { title, .. } => title.insert_str(&text),
                    Modal::NewPane { picker, .. } => picker.paste(&text),
                    Modal::Help { query, scroll } => {
                        query.insert_str(&text);
                        *scroll = 0;
                    }
                    _ => {}
                }
            }
            (None, Mode::Insert) => {
                let bracketed = self.parser.screen().bracketed_paste();
                self.send_to_pane(encode_paste(text, bracketed));
            }
            _ => {}
        }
    }

    fn send_to_pane(&mut self, data: Vec<u8>) {
        if let Some(pane_id) = self.attached.clone() {
            // Typing into a pane jumps back to the live view.
            if self.scroll > 0 {
                self.set_scroll(0);
            }
            if let Some(r) = self.current_recent() {
                self.touch_recent(r);
            }
            self.send(ClientMsg::Input { pane_id, data });
        }
    }

    /// Mouse input over the pane.
    ///
    /// Left-drag selects text and copies it on release; a double click selects (and
    /// copies) a word, a triple click the line, and dragging after them extends by whole
    /// words or lines, like Kitty. The wheel scrolls mimir's
    /// scrollback, unless the pane app asked for mouse reports (e.g. a full-screen TUI;
    /// the wheel is forwarded) or is on the alternate screen (pagers, editors; arrow keys
    /// are sent, like most terminals do).
    pub fn handle_mouse(&mut self, ev: MouseEvent) {
        self.handle_mouse_at(ev, Instant::now());
    }

    /// `handle_mouse` with the time of the event (for click counting).
    pub fn handle_mouse_at(&mut self, ev: MouseEvent, now: Instant) {
        if self.modal.is_some() {
            self.sidebar_drag = false;
            return;
        }
        if self.handle_sidebar_drag(ev) || self.attached.is_none() {
            return;
        }
        let area = ratatui::layout::Rect::new(0, 0, self.term_size.0, self.term_size.1);
        let term = super::ui::layout(area, self.sidebar_layout_width()).term;
        let inside = term.contains(ratatui::layout::Position::new(ev.column, ev.row));
        // Pane-relative cell, clamped so drags past the edge still extend the selection.
        let cell = (
            ev.row.clamp(term.y, term.bottom().saturating_sub(1)) - term.y,
            ev.column.clamp(term.x, term.right().saturating_sub(1)) - term.x,
        );
        match ev.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if inside => {
                self.wheel(ev.kind == MouseEventKind::ScrollUp, cell);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !inside {
                    self.selection = None;
                    self.last_click = None;
                    return;
                }
                let count = match self.last_click {
                    Some((t, (r, c), n))
                        if now.saturating_duration_since(t) <= MULTI_CLICK
                            && r.abs_diff(cell.0) <= 1
                            && c.abs_diff(cell.1) <= 1 =>
                    {
                        n % 3 + 1
                    }
                    _ => 1,
                };
                self.last_click = Some((now, cell, count));
                let unit = match count {
                    1 => SelUnit::Cell,
                    2 => SelUnit::Word,
                    _ => SelUnit::Line,
                };
                let range = unit_range(self.parser.screen(), unit, cell);
                let sel = Selection {
                    anchor: range,
                    head: range,
                    unit,
                    dragging: true,
                };
                self.selection = Some(sel);
                if unit != SelUnit::Cell {
                    self.copy_selection(sel);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(sel) = self.selection.filter(|s| s.dragging) {
                    let head = unit_range(self.parser.screen(), sel.unit, cell);
                    self.selection = Some(Selection { head, ..sel });
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(sel) = self.selection.filter(|s| s.dragging) else {
                    return;
                };
                let head = unit_range(self.parser.screen(), sel.unit, cell);
                let sel = Selection {
                    head,
                    dragging: false,
                    ..sel
                };
                self.selection = Some(sel);
                if sel.head == sel.anchor {
                    if sel.unit == SelUnit::Cell {
                        // A plain click clears the selection.
                        self.selection = None;
                    }
                    // A word/line click was copied on the press already.
                } else {
                    self.copy_selection(sel);
                }
            }
            _ => {}
        }
    }

    /// Resize the sidebar by dragging its right border (any screen). Returns true
    /// when the event was consumed.
    fn handle_sidebar_drag(&mut self, ev: MouseEvent) -> bool {
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let area = ratatui::layout::Rect::new(0, 0, self.term_size.0, self.term_size.1);
                let Some(sb) = super::ui::layout(area, self.sidebar_layout_width()).sidebar else {
                    return false;
                };
                let on_border = ev.column == sb.right().saturating_sub(1)
                    && ev.row >= sb.y
                    && ev.row < sb.bottom();
                if on_border {
                    self.sidebar_drag = true;
                    self.selection = None;
                }
                on_border
            }
            MouseEventKind::Drag(MouseButton::Left) if self.sidebar_drag => {
                // Keep the border under the mouse: width = border column - sidebar x (0).
                if ev.column != self.sidebar_width {
                    self.set_sidebar_width(ev.column);
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) if self.sidebar_drag => {
                self.sidebar_drag = false;
                self.mark_ui_dirty();
                true
            }
            _ => false,
        }
    }

    fn wheel(&mut self, up: bool, (row, col): (u16, u16)) {
        let screen = self.parser.screen();
        if screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None {
            if let Some(b) = encode_wheel(up, col, row, screen.mouse_protocol_encoding()) {
                self.send_to_pane(b);
            }
        } else if screen.alternate_screen() {
            let key = KeyEvent::new(
                if up { KeyCode::Up } else { KeyCode::Down },
                KeyModifiers::NONE,
            );
            if let Some(b) = encode_key(&key, screen.application_cursor()) {
                self.send_to_pane(b.repeat(WHEEL_LINES));
            }
        } else {
            let target = if up {
                self.scroll + WHEEL_LINES
            } else {
                self.scroll.saturating_sub(WHEEL_LINES)
            };
            self.set_scroll(target);
        }
    }

    fn copy_selection(&mut self, sel: Selection) {
        let ((r1, c1), (r2, c2)) = sel.bounds();
        let text = self.parser.screen().contents_between(r1, c1, r2, c2 + 1);
        // Drop the padding the screen adds to the right of each line.
        let text: Vec<&str> = text.lines().map(str::trim_end).collect();
        let text = text.join("\n");
        if text.is_empty() {
            return;
        }
        self.notice(format!("Copied {} characters", text.chars().count()));
        self.clipboard = Some(text);
    }

    pub fn handle_key(&mut self, ev: KeyEvent) {
        if ev.kind == KeyEventKind::Release {
            return;
        }
        self.selection = None;
        let spec = KeySpec::from_event(&ev);
        if spec == self.leader {
            self.pending_keys.clear();
            if self.mode == Mode::Insert {
                self.mode = Mode::Normal;
            } else if self.modal.is_some() {
                self.modal = None;
            } else if let Some(ed) = self.intake_ui.as_mut().filter(|i| i.editing.is_some()) {
                ed.editing = None;
            } else if self.settings.editing.is_some() && self.screen() == Screen::Settings {
                self.settings.editing = None;
                self.settings.error = None;
            } else if let Some(ui) = self.run_ui.as_mut().filter(|u| u.log_focus) {
                ui.log_focus = false;
            } else if self.screen() == Screen::Board && self.board.focus != BoardFocus::Sidebar {
                // All the way out of the board, back to the sidebar.
                self.board.focus = BoardFocus::Sidebar;
            } else if self.page_focused() {
                self.page_focus = None;
            } else if self.run_pane.is_some() {
                // Back from an attached run pane to the run screen.
                self.run_action(Action::Back);
            } else if self.attached.is_some() {
                // Leader twice: pass the leader key itself through.
                let app_cursor = self.parser.screen().application_cursor();
                if let Some(b) = encode_key(&self.leader.to_event(), app_cursor) {
                    self.send_to_pane(b);
                }
                self.mode = Mode::Insert;
            }
            return;
        }
        if self.mode == Mode::Insert {
            if self.attached.is_none() {
                self.mode = Mode::Normal;
                return;
            }
            let app_cursor = self.parser.screen().application_cursor();
            if let Some(b) = encode_key(&ev, app_cursor) {
                self.send_to_pane(b);
            }
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(ev);
            return;
        }
        if self.screen_key(&ev) {
            return;
        }
        if self.scroll > 0 && ev.code == KeyCode::Esc {
            self.set_scroll(0);
            return;
        }
        let ctx = self.screen().ctx();
        match self.keymap.lookup(&mut self.pending_keys, spec, ctx) {
            Lookup::Action(a) => {
                // On a focused page, what moves the sidebar moves inside the page.
                if self.page_focused() && matches!(a, Action::SelectNext | Action::SelectPrev) {
                    return self.page_vertical(a == Action::SelectNext);
                }
                let mut a = a;
                if self.in_page_pane() {
                    match a {
                        Action::SelectNext | Action::SelectPrev => return,
                        // Nothing left of the first tab: back to the page.
                        Action::PrevPane
                            if self
                                .view_session()
                                .is_some_and(|s| self.active_pane_index(s) == 0) =>
                        {
                            a = Action::Back;
                        }
                        _ => {}
                    }
                }
                let a = if self.screen() == Screen::Board {
                    match self.board_focus_action(a) {
                        Some(a) => a,
                        None => return,
                    }
                } else {
                    a
                };
                if self.scroll > 0 && !matches!(a, Action::ScrollUp | Action::ScrollDown) {
                    self.set_scroll(0);
                }
                self.run_action(a);
            }
            Lookup::Pending => {}
            Lookup::None => {
                if self.scroll > 0 {
                    self.set_scroll(0);
                }
            }
        }
    }

    /// Idle Claude panes of the sessions `which` selects, and the number of busy ones.
    fn compact_targets(&self, which: impl Fn(&Session) -> bool) -> (Vec<Id>, usize) {
        let mut ids = vec![];
        let mut busy = 0;
        for s in self.state.sessions.iter().filter(|s| which(s)) {
            for p in &s.panes {
                if !matches!(&p.kind, PaneKind::Agent { agent, .. } if agent == "claude") {
                    continue;
                }
                match p.status {
                    Status::Idle => ids.push(p.id.clone()),
                    Status::Working | Status::Waiting => busy += 1,
                    Status::Exited => {}
                }
            }
        }
        (ids, busy)
    }

    /// Type `/compact` into the idle Claude panes of the sessions matching `which`. Busy
    /// panes are skipped: a waiting pane would take the text as its answer.
    fn compact(&mut self, which: impl Fn(&Session) -> bool) {
        let (ids, busy) = self.compact_targets(which);
        let skipped = if busy > 0 {
            format!(" ({busy} busy, skipped)")
        } else {
            String::new()
        };
        if ids.is_empty() {
            return self.notice(format!("No idle Claude panes to compact{skipped}"));
        }
        let n = ids.len();
        self.notice(format!(
            "Compacting {n} pane{}{skipped}",
            if n == 1 { "" } else { "s" }
        ));
        self.send(ClientMsg::Compact { pane_ids: ids });
    }

    fn set_scroll(&mut self, rows: usize) {
        self.parser.screen_mut().set_scrollback(rows);
        let scroll = self.parser.screen().scrollback();
        if scroll != self.scroll {
            // The selection is in screen coordinates; it would now cover other text.
            self.selection = None;
        }
        self.scroll = scroll;
    }

    pub fn run_action(&mut self, a: Action) {
        let rows = self.rows();
        match a {
            Action::SelectNext
            | Action::SelectPrev
            | Action::SettingsEdit
            | Action::SettingsReset
                if self.screen() == Screen::Settings =>
            {
                self.settings_action(a)
            }
            Action::SettingsEdit | Action::SettingsReset => {}
            Action::SelectNext | Action::SelectPrev => {
                let d = if a == Action::SelectNext { 1 } else { -1 };
                if let Some(s) = sidebar::step(&rows, self.sel.as_ref(), d) {
                    self.set_sel(s);
                }
            }
            Action::NextProject | Action::PrevProject => {
                let d = if a == Action::NextProject { 1 } else { -1 };
                if let Some(s) = sidebar::step_project(&rows, self.sel.as_ref(), d) {
                    self.set_sel(s);
                }
            }
            Action::GotoProject(n) => match sidebar::nth_project(&rows, n as usize) {
                Some(s) => self.set_sel(s),
                None => self.notice(format!("No project {n}")),
            },
            Action::GotoBoard => self.open_board(),
            Action::GotoUsage => self.set_sel(Sel::Usage),
            Action::GotoSettings => self.set_sel(Sel::Settings),
            Action::RefreshUsage => {
                self.send(ClientMsg::RefreshUsage);
                self.notice("Refreshing usage…");
            }
            Action::Back => self.back(),
            Action::BoardView(_)
            | Action::BoardDown
            | Action::BoardUp
            | Action::BoardLeft
            | Action::BoardRight
            | Action::BoardOpen
            | Action::BoardFilter
            | Action::BoardLess
            | Action::BoardMore
            | Action::BoardNextView
            | Action::BoardPrevView
            | Action::RunWorker(_)
            | Action::RunAttach
            | Action::RunLog
            | Action::RunDiff
            | Action::RunMessage
            | Action::RunAnswer
            | Action::RunQuestionPane
            | Action::RunReviewer
            | Action::RunOrchestrator
            | Action::RunOverride
            | Action::RunFullReview
            | Action::RunOpenWorktree
            | Action::RunPause
            | Action::RunAbort
            | Action::RunNextFinding
            | Action::RunPrevFinding
            | Action::RunPrevWorker
            | Action::RunNextWorker
            | Action::RunArchive
            | Action::RunPlan
            | Action::RunOptions
            | Action::GateOptions
            | Action::IntakeNext
            | Action::IntakePrev
            | Action::IntakePick(_)
            | Action::IntakeEdit
            | Action::IntakeSubmit
            | Action::IntakeAssume
            | Action::IntakeReject
            | Action::GateEdit
            | Action::GateDiff
            | Action::GateNote
            | Action::GateApprove
            | Action::GateSendBack
            | Action::GateDraft
            | Action::GateDiscard => self.factory_action(a),
            Action::HubOpen
            | Action::HubCard(_)
            | Action::HubNext
            | Action::HubPrev
            | Action::HubLeft
            | Action::HubRight
            | Action::HubOrchestrator
            | Action::HubCloseChild
            | Action::HubLog
            | Action::HubDiff
            | Action::HubArchive => self.hub_action(a),
            Action::MakeHub => self.confirm_make_hub(),
            Action::Focus => {
                if let Some(Sel::Project(_)) = self.sel {
                    self.run_action(Action::ToggleCollapse);
                } else if self.attached.is_some() {
                    self.enter_insert();
                } else {
                    let k = self
                        .keymap
                        .keys_for(Action::New)
                        .first()
                        .cloned()
                        .unwrap_or_default();
                    self.notice(format!("No pane to focus. Press {k} for a new session."));
                }
            }
            Action::New => {
                let pid = self.selected_project().map(|p| p.id.clone());
                self.modal = Some(Modal::New(Box::new(self.new_modal(pid.as_deref()))));
            }
            Action::NewPane => {
                let Some(s) = self.selected_session() else {
                    return self.notice("No session selected");
                };
                let mut items = vec![("shell".to_string(), NewPane::Shell)];
                for a in &self.agent_names {
                    items.push((a.clone(), NewPane::Agent(a.clone())));
                }
                items.extend(review_items());
                self.modal = Some(Modal::NewPane {
                    session_id: s.id.clone(),
                    picker: Picker::new("New pane", items),
                });
            }
            Action::Review => {
                let Some(s) = self.selected_session() else {
                    return self.notice("No session selected");
                };
                self.modal = Some(Modal::NewPane {
                    session_id: s.id.clone(),
                    picker: Picker::new("Review with", review_items()),
                });
            }
            Action::Pane(n) => self.set_active_pane(n as usize - 1),
            Action::NextPane | Action::PrevPane => {
                let Some(s) = self.view_session() else { return };
                let n = s.panes.len();
                if n > 1 {
                    let cur = self.active_pane_index(s);
                    let next = if a == Action::NextPane {
                        (cur + 1) % n
                    } else {
                        (cur + n - 1) % n
                    };
                    self.set_active_pane(next);
                }
            }
            Action::ClosePane => {
                let Some(s) = self.view_session() else { return };
                let idx = self.active_pane_index(s);
                let Some(p) = s.panes.get(idx) else { return };
                self.modal = Some(Modal::Confirm(Confirm {
                    prompt: format!("Close pane {} ({})? [y/N]", idx + 1, pane_label(p)),
                    yes: ConfirmAction::ClosePane(p.id.clone()),
                    no: None,
                    default_yes: false,
                }));
            }
            Action::Switcher => {
                let items: Vec<(String, Id)> = self
                    .state
                    .sessions
                    .iter()
                    .filter(|s| !s.archived)
                    .map(|s| {
                        let proj = self
                            .state
                            .project(&s.project_id)
                            .map(|p| p.name.as_str())
                            .unwrap_or("?");
                        (format!("{proj} › {}", s.title), s.id.clone())
                    })
                    .collect();
                let cur = self.selected_session().map(|s| s.id.clone());
                let p = Picker::new("Switch session", items)
                    .with_cursor_on(|id| Some(id) == cur.as_ref());
                self.modal = Some(Modal::Switcher(p));
            }
            Action::Palette => self.modal = Some(Modal::Palette(self.palette())),
            Action::NextWaiting => self.jump_attention(),
            Action::Diff => {
                let Some(s) = self.view_session() else {
                    return self.notice("No session selected");
                };
                let session_id = s.id.clone();
                self.pending_pane = Some(PendingPane {
                    session_id: session_id.clone(),
                    known: s.panes.iter().map(|p| p.id.clone()).collect(),
                    input: Some(DIFF_CMD.into()),
                    for_run: false,
                });
                self.send(ClientMsg::AddPane {
                    session_id,
                    pane: NewPane::Shell,
                });
            }
            Action::Archive => {
                let Some(s) = self.selected_session() else {
                    return;
                };
                let session_id = s.id.clone();
                let open_done = self.state.runs.iter().find(|r| {
                    r.session_id.as_deref() == Some(session_id.as_str())
                        && r.stage == crate::factory::Stage::Done
                        && !r.archived
                });
                if let Some(r) = open_done {
                    let run_id = r.id.clone();
                    self.send(ClientMsg::ArchiveRun { run_id });
                } else if s.archived {
                    self.send(ClientMsg::Unarchive { session_id });
                } else {
                    self.modal = Some(Modal::Confirm(Confirm {
                        prompt: format!("Archive \"{}\"? [y/N]", s.title),
                        yes: ConfirmAction::ArchiveAsk(session_id),
                        no: None,
                        default_yes: false,
                    }));
                }
            }
            Action::ToggleArchived => {
                let prev_rows = self.rows();
                self.show_archived = !self.show_archived;
                self.notice(if self.show_archived {
                    "Showing archived sessions"
                } else {
                    "Hiding archived sessions"
                });
                self.reconcile_selection(Some(&prev_rows));
                self.mark_ui_dirty();
            }
            Action::RestartPane => {
                let Some(p) = self.active_pane() else { return };
                if p.status == Status::Exited {
                    let pane_id = p.id.clone();
                    self.send(ClientMsg::RestartPane { pane_id });
                } else {
                    self.notice("Pane is still running");
                }
            }
            Action::ToggleCollapse => {
                let pid = match &self.sel {
                    Some(Sel::Project(id)) => id.clone(),
                    Some(Sel::Board) | None => return,
                    Some(_) => match self.selected_project() {
                        Some(p) => p.id.clone(),
                        None => return,
                    },
                };
                self.run_pane = None;
                if self.collapsed.remove(&pid) {
                    if let Some(first) = sidebar::first_in_project(&self.rows(), &pid) {
                        self.sel = Some(first);
                    }
                } else {
                    self.collapsed.insert(pid.clone());
                    self.sel = Some(Sel::Project(pid));
                }
                self.after_select();
            }
            Action::ScrollUp | Action::ScrollDown => {
                let half = (self.pane_size.1 as usize / 2).max(1);
                let target = if a == Action::ScrollUp {
                    self.scroll + half
                } else {
                    self.scroll.saturating_sub(half)
                };
                self.set_scroll(target);
            }
            Action::ToggleSidebar => {
                self.show_sidebar = !self.show_sidebar;
                let (c, r) = self.term_size;
                self.set_term_size(c, r);
            }
            Action::SidebarNarrower | Action::SidebarWider => {
                let w = if a == Action::SidebarWider {
                    self.sidebar_width.saturating_add(SIDEBAR_STEP)
                } else {
                    self.sidebar_width.saturating_sub(SIDEBAR_STEP)
                };
                // A hidden sidebar just reappears at its current width.
                let w = if self.show_sidebar {
                    w
                } else {
                    self.sidebar_width
                };
                self.set_sidebar_width(w);
                self.mark_ui_dirty();
            }
            Action::Compact => match self.selected_session() {
                Some(s) => {
                    let id = s.id.clone();
                    self.compact(|s| s.id == id);
                }
                None => self.notice("No session selected"),
            },
            Action::CompactAll => {
                let (ids, _) = self.compact_targets(|s| !s.archived);
                if ids.is_empty() {
                    self.compact(|s| !s.archived);
                } else {
                    let n = ids.len();
                    self.modal = Some(Modal::Confirm(Confirm {
                        prompt: format!(
                            "Compact {n} idle Claude pane{} across all sessions? [y/N] (Esc cancels)",
                            if n == 1 { "" } else { "s" }
                        ),
                        yes: ConfirmAction::CompactAll,
                        no: None,
                        default_yes: false,
                    }));
                }
            }
            Action::Help => {
                self.modal = Some(Modal::Help {
                    scroll: 0,
                    query: TextInput::default(),
                })
            }
            Action::Quit => self.quit = true,
            Action::QuitDaemon => {
                self.modal = Some(Modal::Confirm(Confirm {
                    prompt: "Quit. Also stop the daemon and all agents? [y/N] (Esc cancels)".into(),
                    yes: ConfirmAction::ShutdownAndQuit,
                    no: Some(ConfirmAction::Quit),
                    default_yes: false,
                }));
            }
        }
    }

    /// Next item needing you, after the current one (wrapping): runs that need you (oldest
    /// first), then Waiting manual sessions; failing those, the next Idle manual session.
    fn jump_attention(&mut self) {
        let manual: Vec<&Session> = self
            .state
            .sessions
            .iter()
            .filter(|s| {
                !s.archived
                    && s.run_id
                        .as_deref()
                        .is_none_or(|r| self.state.run(r).is_none())
            })
            .collect();
        let mut targets: Vec<Sel> = self
            .state
            .runs_needing_you()
            .iter()
            .map(|r| Sel::Run(r.id.clone()))
            .collect();
        targets.extend(
            manual
                .iter()
                .filter(|s| s.status() == Status::Waiting)
                .map(|s| Sel::Session(s.id.clone())),
        );
        if targets.is_empty() {
            targets.extend(
                manual
                    .iter()
                    .filter(|s| s.status() == Status::Idle)
                    .map(|s| Sel::Session(s.id.clone())),
            );
        }
        if targets.is_empty() {
            return self.notice("Nothing needs you");
        }
        let same = |a: &Sel, b: &Sel| {
            *a == b.canonical() || (a.run_id().is_some() && a.run_id() == b.run_id())
        };
        let cur = self
            .sel
            .as_ref()
            .and_then(|c| targets.iter().position(|t| same(t, c)));
        let next = match cur {
            Some(i) => targets[(i + 1) % targets.len()].clone(),
            None => targets[0].clone(),
        };
        if let Sel::Session(id) = &next {
            let id = id.clone();
            self.select_session(&id);
        } else {
            self.set_sel(next);
        }
    }

    /// The New dialog on its project page: every folder under `projects_dirs` plus the
    /// known projects, recently used first, the cursor on `preselect`.
    fn new_modal(&self, preselect: Option<&str>) -> NewModal {
        let canon =
            |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let last_used = |pid: &str| {
            self.state
                .sessions
                .iter()
                .filter(|s| s.project_id == pid)
                .map(|s| s.created_at)
                .chain(
                    self.state
                        .runs
                        .iter()
                        .filter(|r| r.project_id == pid)
                        .map(|r| r.created_at),
                )
                .max()
                .unwrap_or(0)
        };
        let mut entries: Vec<(u64, String, ProjectChoice)> = vec![];
        let mut seen: Vec<Id> = vec![];
        for dir in crate::config::discover_projects(&self.projects_dirs) {
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let c = canon(&dir);
            match self.state.projects.iter().find(|p| canon(&p.path) == c) {
                Some(p) => {
                    seen.push(p.id.clone());
                    entries.push((
                        last_used(&p.id),
                        p.name.clone(),
                        ProjectChoice::Existing(p.id.clone()),
                    ))
                }
                None => entries.push((0, name, ProjectChoice::Discovered(dir))),
            }
        }
        // Known projects outside projects_dirs.
        for p in &self.state.projects {
            if !seen.contains(&p.id) {
                entries.push((
                    last_used(&p.id),
                    p.name.clone(),
                    ProjectChoice::Existing(p.id.clone()),
                ));
            }
        }
        // Stable sort keeps the folder mtime order among equally (un)used ones.
        entries.sort_by_key(|e| std::cmp::Reverse(e.0));
        let items: Vec<(String, ProjectChoice)> =
            entries.into_iter().map(|(_, n, c)| (n, c)).collect();
        let pre = preselect.map(|s| s.to_string());
        let projects = Picker::new("New: project", items).with_cursor_on(
            |c| matches!((c, &pre), (ProjectChoice::Existing(id), Some(p)) if id == p),
        );
        NewModal {
            page: NewPage::Project,
            projects,
            project_id: None,
            focus: NewField::Kind,
            kind: NewKind::Normal,
            is_git: false,
            folder: String::new(),
            checked_out: None,
            base: String::new(),
            title: TextInput::default(),
            worktree: true,
            branch: BranchChooser::default(),
            agents: self.agent_names.clone(),
            agent: 0,
            in_place: false,
            target: Target::Pr,
            skip_review: false,
            reviewer: self.default_reviewer,
            approve_findings: self.default_approve_findings,
            request: TextArea::default(),
            quick: false,
        }
    }

    /// New pressed again on the project page: a normal session in the first projects dir.
    fn open_base_session(&mut self, mut m: Box<NewModal>) -> Option<Modal> {
        let Some(dir) = self.projects_dirs.first() else {
            self.notice("No projects_dirs configured");
            return Some(Modal::New(m));
        };
        let dir = crate::config::expand_tilde(dir);
        if !dir.is_dir() {
            self.notice(format!("{} does not exist", dir.display()));
            return Some(Modal::New(m));
        }
        m.quick = true;
        let canon =
            |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let c = canon(&dir);
        let existing = self
            .state
            .projects
            .iter()
            .find(|p| canon(&p.path) == c)
            .map(|p| p.id.clone());
        match existing {
            Some(id) => {
                self.choose_new_project(&mut m, &id);
                Some(Modal::New(m))
            }
            None => {
                self.expect_new_project(m);
                self.send(ClientMsg::AddProject {
                    path: dir,
                    name: None,
                    default_agent: None,
                });
                None
            }
        }
    }

    /// Point the New dialog at project `id` and show its form with that project's remembered
    /// choices (typed title and request text are kept).
    pub(crate) fn choose_new_project(&self, m: &mut NewModal, id: &str) {
        let Some(p) = self.state.project(id) else {
            return;
        };
        let repo = p.path.clone();
        let d = self.new_defaults.get(id).cloned().unwrap_or_default();
        m.project_id = Some(id.to_string());
        m.page = NewPage::Form;
        m.is_git = repo.join(".git").exists();
        m.folder = repo
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| p.name.clone());
        m.checked_out = if m.is_git {
            crate::git::current_branch(&repo)
        } else {
            None
        };
        m.base = self.base_branch(&p.name, &repo);
        m.kind = if m.quick { NewKind::Normal } else { d.kind };
        m.worktree = d.worktree;
        m.branch = BranchChooser::new(
            String::new(),
            if m.is_git {
                crate::git::list_branches(&repo)
            } else {
                vec![]
            },
        );
        m.title_changed();
        m.agents = self.agent_names.clone();
        let agent = d.agent.unwrap_or_else(|| p.default_agent.clone());
        m.agent = m
            .agents
            .iter()
            .position(|a| *a == agent)
            .or_else(|| m.agents.iter().position(|a| *a == p.default_agent))
            .unwrap_or(0);
        m.in_place = d.in_place;
        m.target = d.target.unwrap_or(if crate::git::has_remote(&repo) {
            Target::Pr
        } else {
            Target::LocalMerge
        });
        m.skip_review = d.skip_review;
        m.reviewer = d.reviewer.unwrap_or(self.default_reviewer);
        m.approve_findings = d.approve_findings.unwrap_or(self.default_approve_findings);
        m.focus = match m.kind {
            NewKind::Normal | NewKind::Hub if m.title.value().trim().is_empty() => NewField::Title,
            NewKind::Builder if m.is_git && m.request.is_blank() => NewField::Request,
            _ => NewField::Kind,
        };
    }

    pub fn is_project_dir(&self, project_id: Option<&str>, dir: &std::path::Path) -> bool {
        let canon =
            |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        project_id
            .and_then(|id| self.state.project(id))
            .is_some_and(|p| canon(&p.path) == canon(dir))
    }

    fn handle_modal_key(&mut self, ev: KeyEvent) {
        let Some(modal) = self.modal.take() else {
            return;
        };
        self.modal = self.modal_key(modal, ev);
    }

    /// Handle a key in a modal; returns the modal to show next (None closes it).
    fn modal_key(&mut self, modal: Modal, ev: KeyEvent) -> Option<Modal> {
        match modal {
            Modal::Help {
                mut scroll,
                mut query,
            } => {
                match ev.code {
                    KeyCode::Esc if !query.value().is_empty() => {
                        query = TextInput::default();
                        scroll = 0;
                    }
                    KeyCode::Esc | KeyCode::Enter => return None,
                    KeyCode::Down => scroll = scroll.saturating_add(1),
                    KeyCode::Up => scroll = scroll.saturating_sub(1),
                    KeyCode::PageDown => scroll = scroll.saturating_add(10),
                    KeyCode::PageUp => scroll = scroll.saturating_sub(10),
                    _ => {
                        let before = query.value();
                        if query.handle_key(&ev) && query.value() != before {
                            scroll = 0;
                        }
                    }
                }
                Some(Modal::Help { scroll, query })
            }
            Modal::Confirm(c) => match ev.code {
                KeyCode::Char('y' | 'Y') => self.confirm_action(c.yes),
                KeyCode::Char('n' | 'N') => c.no.and_then(|a| self.confirm_action(a)),
                KeyCode::Enter => {
                    if c.default_yes {
                        self.confirm_action(c.yes)
                    } else {
                        c.no.and_then(|a| self.confirm_action(a))
                    }
                }
                KeyCode::Esc => None,
                _ => Some(Modal::Confirm(c)),
            },
            Modal::Switcher(mut p) => match p.handle_key(&ev) {
                PickerOutcome::Chosen(id) => {
                    self.select_session(&id);
                    None
                }
                PickerOutcome::Cancel => None,
                PickerOutcome::Continue => Some(Modal::Switcher(p)),
            },
            Modal::Palette(mut p) => match p.handle_key(&ev) {
                PickerOutcome::Chosen(PaletteItem::Action(a)) => {
                    self.run_action(a);
                    self.modal.take()
                }
                PickerOutcome::Chosen(PaletteItem::Run(id)) => {
                    self.touch_recent(RecentRef::Run(id.clone()));
                    self.set_sel(Sel::Run(id));
                    None
                }
                PickerOutcome::Cancel => None,
                PickerOutcome::Continue => Some(Modal::Palette(p)),
            },
            m @ (Modal::Text { .. }
            | Modal::Message { .. }
            | Modal::Answer { .. }
            | Modal::Note { .. }
            | Modal::EditPr { .. }
            | Modal::Escalation { .. }
            | Modal::ApproveFindings { .. }
            | Modal::FollowUp { .. }
            | Modal::Plan { .. }
            | Modal::Respond { .. }
            | Modal::RunOptions { .. }) => self.factory_modal_key(m, ev),
            Modal::NewPane {
                session_id,
                mut picker,
            } => match picker.handle_key(&ev) {
                PickerOutcome::Chosen(pane) => {
                    if let Some(s) = self.state.session(&session_id) {
                        self.pending_pane = Some(PendingPane {
                            session_id: session_id.clone(),
                            known: s.panes.iter().map(|p| p.id.clone()).collect(),
                            input: None,
                            for_run: false,
                        });
                    }
                    self.send(ClientMsg::AddPane { session_id, pane });
                    None
                }
                PickerOutcome::Cancel => None,
                PickerOutcome::Continue => Some(Modal::NewPane { session_id, picker }),
            },
            Modal::AgentView(v) => v.key(&ev).map(Modal::AgentView),
            Modal::New(m) => self.new_key(m, ev),
        }
    }

    fn confirm_action(&mut self, a: ConfirmAction) -> Option<Modal> {
        match a {
            ConfirmAction::ClosePane(pane_id) => self.send(ClientMsg::ClosePane { pane_id }),
            ConfirmAction::ArchiveAsk(session_id) => {
                let wt = self
                    .state
                    .session(&session_id)
                    .and_then(|s| s.worktree.as_ref());
                if let Some(wt) = wt {
                    let prompt = if wt.created_branch {
                        format!("Remove the worktree and branch {} too? [y/N]", wt.branch)
                    } else {
                        format!(
                            "Remove the worktree too? (branch {} is kept) [y/N]",
                            wt.branch
                        )
                    };
                    return Some(Modal::Confirm(Confirm {
                        prompt,
                        yes: ConfirmAction::Archive {
                            session_id: session_id.clone(),
                            remove_worktree: true,
                        },
                        no: Some(ConfirmAction::Archive {
                            session_id,
                            remove_worktree: false,
                        }),
                        default_yes: false,
                    }));
                }
                self.send(ClientMsg::Archive {
                    session_id,
                    remove_worktree: false,
                });
            }
            ConfirmAction::Archive {
                session_id,
                remove_worktree,
            } => self.send(ClientMsg::Archive {
                session_id,
                remove_worktree,
            }),
            ConfirmAction::Quit => self.quit = true,
            ConfirmAction::CompactAll => self.compact(|s| !s.archived),
            ConfirmAction::ShutdownAndQuit => {
                self.send(ClientMsg::Shutdown);
                self.quit = true;
            }
            ConfirmAction::AbortRun(run_id) => self.send(ClientMsg::AbortRun { run_id }),
            ConfirmAction::RejectIntake(run_id) => {
                self.intake_ui = None;
                self.send(ClientMsg::AnswerIntake {
                    run_id,
                    answers: vec![],
                    mode: crate::factory::AnswerMode::Reject,
                });
            }
            ConfirmAction::ArchiveRun(run_id) => self.send(ClientMsg::ArchiveRun { run_id }),
            ConfirmAction::MakeHub {
                session_id,
                pane_id,
            } => self.send(ClientMsg::MakeHub {
                session_id,
                pane_id,
            }),
            ConfirmAction::CloseChild {
                session_id,
                child_id,
            } => self.send(ClientMsg::CloseChild {
                session_id,
                child_id,
            }),
            ConfirmAction::DiscardRun(run_id) => {
                self.gate_drafts.remove(&run_id);
                self.send(ClientMsg::Gate {
                    run_id,
                    action: crate::factory::GateAction::Discard,
                });
            }
        }
        None
    }

    /// The key is a single-key binding of the New action.
    fn is_new_key(&self, ev: &KeyEvent) -> bool {
        let spec = KeySpec::from_event(ev);
        self.keymap
            .keys_for(Action::New)
            .iter()
            .filter_map(|k| crate::keymap::parse_seq(k))
            .any(|seq| seq.len() == 1 && seq[0] == spec)
    }

    fn new_key(&mut self, mut m: Box<NewModal>, ev: KeyEvent) -> Option<Modal> {
        if ev.code == KeyCode::Esc {
            return None;
        }
        if m.page == NewPage::Project {
            if m.projects.query.value().is_empty() && self.is_new_key(&ev) {
                return self.open_base_session(m);
            }
            match m.projects.handle_key(&ev) {
                PickerOutcome::Chosen(ProjectChoice::Existing(id)) => {
                    self.choose_new_project(&mut m, &id)
                }
                PickerOutcome::Chosen(ProjectChoice::Discovered(path)) => {
                    // Register the folder as a project; the dialog reopens on its form as soon
                    // as the daemon reports it (see apply_pending_project).
                    self.expect_new_project(m);
                    self.send(ClientMsg::AddProject {
                        path,
                        name: None,
                        default_agent: None,
                    });
                    return None;
                }
                PickerOutcome::Cancel => return None,
                PickerOutcome::Continue => {}
            }
            return Some(Modal::New(m));
        }
        if factory::is_submit(&ev) {
            return self.submit_new(m);
        }
        let shift_tab = ev.code == KeyCode::BackTab
            || (ev.code == KeyCode::Tab && ev.modifiers.contains(KeyModifiers::SHIFT));
        if shift_tab {
            m.move_focus(false);
            return Some(Modal::New(m));
        }
        if ev.code == KeyCode::Tab {
            m.move_focus(true);
            return Some(Modal::New(m));
        }
        let last = m.fields().last() == Some(&m.focus);
        match m.focus {
            NewField::Project => match ev.code {
                KeyCode::Enter | KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
                    // Back to the project page: unfiltered, the cursor on the current one.
                    m.page = NewPage::Project;
                    m.quick = false;
                    let pid = m.project_id.clone();
                    let items = std::mem::take(&mut m.projects.items);
                    m.projects = Picker::new("New: project", items).with_cursor_on(
                        |c| matches!((c, &pid), (ProjectChoice::Existing(id), Some(p)) if id == p),
                    );
                }
                KeyCode::Down => m.move_focus(true),
                KeyCode::Up => m.move_focus(false),
                _ => {}
            },
            NewField::Request => {
                m.request.handle_key(&ev);
            }
            NewField::Branch => match ev.code {
                KeyCode::Enter => match self.check_branch(&m) {
                    Ok(_) => m.move_focus(true),
                    Err(e) => self.error(e),
                },
                _ => m.branch.handle_key(&ev),
            },
            NewField::Title => match ev.code {
                KeyCode::Enter if last => return self.submit_new(m),
                KeyCode::Enter | KeyCode::Down => m.move_focus(true),
                KeyCode::Up => m.move_focus(false),
                _ => {
                    if m.title.handle_key(&ev) {
                        m.title_changed();
                    }
                }
            },
            _ => match ev.code {
                KeyCode::Enter if last => return self.submit_new(m),
                KeyCode::Enter | KeyCode::Down => m.move_focus(true),
                KeyCode::Up => m.move_focus(false),
                KeyCode::Right | KeyCode::Char(' ') => {
                    m.cycle(true);
                }
                KeyCode::Left => {
                    m.cycle(false);
                }
                _ => {}
            },
        }
        Some(Modal::New(m))
    }

    /// The worktree branch of a new session: `Ok(Some(branch))` for a worktree on it,
    /// `Ok(None)` when it's already checked out in the project folder (the session runs
    /// there), `Err` when it's checked out elsewhere (git can't check it out twice).
    fn check_branch(&self, m: &NewModal) -> Result<Option<String>, String> {
        let sel = m.branch.selected();
        if sel.name.is_empty() {
            return Err("Name the branch (or give the session a title)".into());
        }
        match &sel.checked_out {
            None => Ok(Some(sel.name)),
            // Already checked out in the project folder: git won't check it out in a second
            // worktree, so run the session in the project folder.
            Some(p) if self.is_project_dir(m.project_id.as_deref(), p) => Ok(None),
            Some(p) => Err(format!(
                "{} is already checked out in {}; git can't check it out twice",
                sel.name,
                p.display()
            )),
        }
    }

    /// Submit the New dialog's form; returns the modal to keep showing when something is
    /// missing.
    fn submit_new(&mut self, mut m: Box<NewModal>) -> Option<Modal> {
        let project_id = m.project_id.clone()?;
        match m.kind {
            NewKind::Normal | NewKind::Hub => {
                let hub = m.kind == NewKind::Hub;
                let title = m.title.value().trim().to_string();
                if title.is_empty() {
                    m.focus = NewField::Title;
                    self.notice("Give the session a title");
                    return Some(Modal::New(m));
                }
                let Some(agent) = m.agent_name().map(str::to_string) else {
                    m.focus = NewField::Agent;
                    self.notice("No agent configured");
                    return Some(Modal::New(m));
                };
                if hub && agent != "claude" {
                    m.focus = NewField::Agent;
                    self.notice("A hub needs the claude agent");
                    return Some(Modal::New(m));
                }
                let (worktree, branch) = if m.effective_worktree() {
                    match self.check_branch(&m) {
                        Ok(Some(b)) => (true, Some(b)),
                        Ok(None) => (false, None),
                        Err(e) => {
                            m.focus = NewField::Branch;
                            self.error(e);
                            return Some(Modal::New(m));
                        }
                    }
                } else {
                    (false, None)
                };
                self.send(ClientMsg::CreateSession {
                    project_id: project_id.clone(),
                    title,
                    worktree,
                    branch,
                    agent,
                    hub,
                });
            }
            NewKind::Builder => {
                if !m.is_git {
                    m.focus = NewField::Kind;
                    self.notice("A builder request needs a git repository");
                    return Some(Modal::New(m));
                }
                if m.request.is_blank() {
                    m.focus = NewField::Request;
                    self.notice("Describe the request (or paste a Linear issue key/URL)");
                    return Some(Modal::New(m));
                }
                let in_place = m.in_place();
                let target = m.effective_target();
                let skip_review = m.skip_review;
                let reviewer = m.reviewer;
                let approve_findings = !skip_review && m.approve_findings;
                self.send(ClientMsg::NewRun {
                    project_id: project_id.clone(),
                    request: m.request.value().trim().to_string(),
                    target,
                    skip_review,
                    in_place,
                    reviewer,
                    approve_findings,
                });
                let ends = match target {
                    _ if in_place => format!(
                        "Request queued; it ends in a commit on {} in the project folder",
                        m.checked_out.as_deref().unwrap_or("the checked-out branch")
                    ),
                    Target::Pr => "Request queued; it ends in a pull request".into(),
                    Target::LocalMerge => "Request queued; it ends in a local merge".into(),
                };
                self.notice(if skip_review {
                    format!("{ends}; review skipped")
                } else if approve_findings {
                    format!("{ends}; you approve review follow-ups")
                } else if reviewer == RunReviewer::Syna {
                    format!("{ends}; reviewed by syna")
                } else {
                    ends
                });
            }
        }
        self.new_defaults.insert(project_id, m.defaults());
        self.mark_ui_dirty();
        None
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::sidebar::tests::fake_state;
    use std::path::PathBuf;

    /// Scratch projects root containing `shop/` that looks like a git repo.
    fn fake_projects_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("mimir-client-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("shop/.git")).unwrap();
        root
    }

    pub fn app_with_state() -> App {
        let mut st = fake_state();
        st.ui.selected_session = Some("s1".into());
        app_with(st)
    }

    /// An app that received `st` (project p1's path is a fake git repo).
    pub fn app_with(mut st: AppState) -> App {
        let root = fake_projects_root();
        let cfg = Config {
            projects_dirs: vec![root.display().to_string()],
            ..Config::default()
        };
        let mut app = App::new(&cfg, vec!["claude".into(), "agy".into()]);
        app.set_term_size(120, 40);
        st.projects[0].path = root.join("shop");
        app.handle_server(ServerMsg::State(st));
        app.outbox.clear();
        app
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn activity_sampling_records_deltas_and_prunes() {
        let mut app = app_with(crate::sidebar::tests::factory_state());
        let set_diff = |app: &mut App, d: (u32, u32)| {
            let mut st = app.state.clone();
            st.runs[0].workers[0].diff = d;
            app.handle_server(ServerMsg::State(st));
        };
        set_diff(&mut app, (10, 2));
        app.sample_activity(); // baseline
        set_diff(&mut app, (30, 4));
        app.sample_activity();
        set_diff(&mut app, (30, 4));
        app.sample_activity();
        let (rid, wid) = (
            app.state.runs[0].id.clone(),
            app.state.runs[0].workers[0].id.clone(),
        );
        assert_eq!(app.worker_activity(&rid, &wid), vec![0, 22, 0]);
        for _ in 0..ACTIVITY_SAMPLES + 5 {
            app.sample_activity();
        }
        assert_eq!(app.worker_activity(&rid, &wid).len(), ACTIVITY_SAMPLES);
        // The worker disappears: its history goes too.
        let mut st = app.state.clone();
        st.runs[0].workers.remove(0);
        app.handle_server(ServerMsg::State(st));
        app.sample_activity();
        assert!(app.worker_activity(&rid, &wid).is_empty());
        assert!(app.animating(), "a running build animates");
    }
    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            app.handle_key(key(c));
        }
    }

    #[test]
    fn restores_selection_and_attaches() {
        let mut app = App::new(&Config::default(), vec!["claude".into()]);
        app.set_term_size(120, 40);
        assert!(matches!(app.outbox[0], ClientMsg::Resize { .. }));
        let mut st = fake_state();
        st.ui.selected_session = Some("s2".into());
        st.ui.selected_pane.insert("s2".into(), 1);
        app.handle_server(ServerMsg::State(st));
        assert_eq!(app.sel, Some(Sel::Session("s2".into())));
        assert!(
            app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::Attach { pane_id } if pane_id == "s2-p2"))
        );
    }

    #[test]
    fn navigation_switches_attachment_and_debounces_ui() {
        let mut app = app_with_state();
        app.handle_key(key('j'));
        assert_eq!(app.sel, Some(Sel::Session("s2".into())));
        assert!(matches!(&app.outbox[0], ClientMsg::Attach { pane_id } if pane_id == "s2-p1"));
        app.handle_key(key('2'));
        assert_eq!(app.attached.as_deref(), Some("s2-p2"));
        assert!(
            !app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::UpdateUi(_)))
        );
        app.tick(Instant::now() + Duration::from_secs(1));
        let ui = app.outbox.iter().find_map(|m| match m {
            ClientMsg::UpdateUi(u) => Some(u.clone()),
            _ => None,
        });
        let ui = ui.expect("UpdateUi sent");
        assert_eq!(ui.selected_session.as_deref(), Some("s2"));
        assert_eq!(ui.selected_pane.get("s2"), Some(&1));
        app.handle_key(key('J'));
        assert_eq!(app.sel, Some(Sel::Session("s3".into())));
    }

    #[test]
    fn insert_mode_and_leader() {
        let mut app = app_with_state();
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Insert);
        app.handle_key(key('q'));
        app.handle_key(ctrl('c'));
        assert!(!app.quit);
        let inputs: Vec<Vec<u8>> = app
            .outbox
            .drain(..)
            .filter_map(|m| match m {
                ClientMsg::Input { data, .. } => Some(data),
                _ => None,
            })
            .collect();
        assert_eq!(inputs, vec![b"q".to_vec(), vec![3]]);
        // Leader (ctrl-space, delivered as NUL by some terminals) returns to normal.
        app.handle_key(KeyEvent::new(KeyCode::Null, KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.outbox.is_empty());
        // Leader again sends the leader byte through.
        app.handle_key(ctrl(' '));
        assert!(matches!(&app.outbox[0], ClientMsg::Input { data, .. } if data == &vec![0u8]));
        assert_eq!(app.mode, Mode::Insert);
    }

    fn rses(id: &str) -> RecentRef {
        RecentRef::Session(id.into())
    }
    fn rrun(id: &str) -> RecentRef {
        RecentRef::Run(id.into())
    }
    fn recent_rows(app: &App) -> Vec<RecentRef> {
        app.rows()
            .into_iter()
            .filter_map(|r| match r {
                Row::Recent { item } => Some(item),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn typing_into_a_session_bumps_it_to_recent() {
        let mut st = fake_state();
        st.ui.selected_session = Some("s1".into());
        st.ui.recent = vec![rses("s3"), rses("s2")];
        let mut app = app_with(st);
        assert_eq!(recent_rows(&app), vec![rses("s3"), rses("s2")]);
        // Moving the cursor doesn't count as using it.
        app.handle_key(key('j'));
        app.handle_key(key('k'));
        assert_eq!(app.recent, vec![rses("s3"), rses("s2")]);
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Insert);
        app.handle_key(key('x'));
        assert_eq!(recent_rows(&app), vec![rses("s1"), rses("s3"), rses("s2")]);
        // Typing on into the same session changes nothing (no extra UI save).
        app.tick(Instant::now() + Duration::from_secs(1));
        app.outbox.clear();
        app.handle_key(key('y'));
        app.tick(Instant::now() + Duration::from_secs(2));
        assert!(
            !app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::UpdateUi(_)))
        );
    }

    #[test]
    fn recent_rows_dont_reorder_under_the_cursor() {
        let mut st = fake_state();
        st.ui.recent = vec![rses("s3"), rses("s2"), rses("s1")];
        let mut app = app_with(st);
        app.set_sel(Sel::Recent(rses("s3")));
        assert_eq!(app.attached.as_deref(), Some("s3-p1"));
        app.handle_key(key('j'));
        assert_eq!(app.sel, Some(Sel::Recent(rses("s2"))));
        assert_eq!(app.attached.as_deref(), Some("s2-p1"));
        assert_eq!(app.screen(), Screen::Pane);
        app.handle_key(key('j'));
        assert_eq!(app.sel, Some(Sel::Recent(rses("s1"))));
        assert_eq!(app.recent, vec![rses("s3"), rses("s2"), rses("s1")]);
        // Off the last Recent row into the project list.
        app.handle_key(key('j'));
        assert_eq!(app.sel, Some(Sel::Session("s1".into())));
        app.handle_key(key('k'));
        // Typing on a Recent row moves the item up; the cursor follows it.
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(key('x'));
        assert_eq!(app.recent, vec![rses("s1"), rses("s3"), rses("s2")]);
        assert_eq!(app.sel, Some(Sel::Recent(rses("s1"))));
        assert_eq!(app.attached.as_deref(), Some("s1-p1"));
    }

    #[test]
    fn recent_row_acts_like_the_main_row() {
        let mut st = crate::sidebar::tests::factory_state();
        st.ui.recent = vec![rrun("r1aaaaaa"), rses("s2"), rrun("r3cccccc")];
        st.ui.collapsed = vec!["p1".into()];
        let mut app = app_with(st);
        for (recent, main) in [
            (rrun("r1aaaaaa"), Sel::Run("r1aaaaaa".into())),
            (rses("s2"), Sel::Session("s2".into())),
            (rrun("r3cccccc"), Sel::Run("r3cccccc".into())),
        ] {
            app.set_sel(main);
            let want = (
                app.screen(),
                app.attached.clone(),
                app.selected_run().map(|r| r.id.clone()),
                app.selected_session().map(|s| s.id.clone()),
                app.selected_project().map(|p| p.id.clone()),
            );
            app.collapsed.insert("p1".into());
            app.set_sel(Sel::Recent(recent.clone()));
            let got = (
                app.screen(),
                app.attached.clone(),
                app.selected_run().map(|r| r.id.clone()),
                app.selected_session().map(|s| s.id.clone()),
                app.selected_project().map(|p| p.id.clone()),
            );
            assert_eq!(got, want, "{recent:?}");
            // Selecting a Recent row doesn't expand its project.
            assert!(app.collapsed.contains("p1"));
        }
        // Restored on reopen like the main row.
        assert_eq!(app.ui_state().factory.selected_run, Some("r3cccccc".into()));
        app.set_sel(Sel::Recent(rses("s2")));
        assert_eq!(app.ui_state().selected_session, Some("s2".into()));
        // The item drops out of Recent: the cursor moves to its main row (or its
        // collapsed project).
        app.recent = vec![rrun("r1aaaaaa")];
        let st = app.state.clone();
        app.handle_server(ServerMsg::State(st));
        assert_eq!(app.sel, Some(Sel::Project("p1".into())));
        app.set_sel(Sel::Recent(rrun("r1aaaaaa")));
        app.collapsed.clear();
        app.recent.clear();
        let st = app.state.clone();
        app.handle_server(ServerMsg::State(st));
        assert_eq!(app.sel, Some(Sel::Run("r1aaaaaa".into())));
    }

    #[test]
    fn recent_round_trips_through_ui_state() {
        let mut st = fake_state();
        st.ui.recent = vec![rses("s2"), rses("gone"), rrun("nope"), rses("s4")];
        let app = app_with(st.clone());
        // Unknown ids are pruned; archived ones are kept (shown with the archived toggle).
        assert_eq!(app.ui_state().recent, vec![rses("s2"), rses("s4")]);
        st.ui = app.ui_state();
        let again = app_with(st);
        assert_eq!(again.recent, vec![rses("s2"), rses("s4")]);
        // At most RECENT_KEEP entries are kept.
        let mut app = again;
        for i in 0..30 {
            app.touch_recent(rses(&format!("x{i}")));
        }
        assert_eq!(app.recent.len(), RECENT_KEEP);
        assert_eq!(app.recent[0], rses("x29"));
    }

    fn new_modal(app: &App) -> &NewModal {
        match &app.modal {
            Some(Modal::New(m)) => m,
            m => panic!("no New modal: {m:?}"),
        }
    }
    fn new_modal_mut(app: &mut App) -> &mut NewModal {
        match &mut app.modal {
            Some(Modal::New(m)) => m,
            m => panic!("no New modal: {m:?}"),
        }
    }

    #[test]
    fn new_session_flow() {
        let mut app = app_with_state();
        app.handle_key(key('N'));
        assert_eq!(new_modal(&app).page, NewPage::Project);
        // Preselected project is the current one (shop); Enter opens its form, on the title.
        app.handle_key(code(KeyCode::Enter));
        let m = new_modal(&app);
        assert_eq!(m.page, NewPage::Form);
        assert_eq!(m.focus, NewField::Title);
        assert_eq!(
            m.fields(),
            vec![
                NewField::Project,
                NewField::Kind,
                NewField::Title,
                NewField::Worktree,
                NewField::Branch,
                NewField::Agent
            ]
        );
        type_str(&mut app, "Fix Login Bug");
        // The branch follows the title.
        assert_eq!(
            new_modal(&app).branch.selected().name,
            "mimir/fix-login-bug"
        );
        app.handle_key(code(KeyCode::Tab)); // worktree (on)
        app.handle_key(code(KeyCode::Tab)); // branch (default)
        app.handle_key(code(KeyCode::Tab)); // agent
        assert_eq!(new_modal(&app).focus, NewField::Agent);
        app.handle_key(code(KeyCode::Right)); // agy
        app.handle_key(code(KeyCode::Enter)); // last row: submit
        assert!(app.modal.is_none());
        match &app.outbox[0] {
            ClientMsg::CreateSession {
                project_id,
                title,
                worktree,
                branch,
                agent,
                hub,
            } => {
                assert!(!hub);
                assert_eq!(project_id, "p1");
                assert_eq!(title, "Fix Login Bug");
                assert!(*worktree);
                assert_eq!(branch.as_deref(), Some("mimir/fix-login-bug"));
                assert_eq!(agent, "agy");
            }
            m => panic!("unexpected {m:?}"),
        }
        // Focus from the daemon selects and enters insert mode.
        app.handle_server(ServerMsg::Focus {
            session_id: "s3".into(),
        });
        assert_eq!(app.sel, Some(Sel::Session("s3".into())));
        assert_eq!(app.mode, Mode::Insert);
    }

    #[test]
    fn new_twice_opens_normal_session_in_base_dir() {
        let mut app = app_with_state();
        let root = std::path::PathBuf::from(&app.projects_dirs[0]);
        // Base dir not a project yet: it is added, then the form opens as Normal on the title.
        app.handle_key(key('N'));
        app.handle_key(key('N'));
        assert!(app.modal.is_none());
        match &app.outbox[0] {
            ClientMsg::AddProject { path, .. } => assert_eq!(path, &root),
            m => panic!("unexpected {m:?}"),
        }
        let mut st = app.state.clone();
        let mut p = st.projects[0].clone();
        p.id = "p9".into();
        p.name = "base".into();
        p.path = root;
        st.projects.push(p);
        app.handle_server(ServerMsg::State(st));
        let m = new_modal(&app);
        assert_eq!(m.page, NewPage::Form);
        assert_eq!(m.kind, NewKind::Normal);
        assert_eq!(m.focus, NewField::Title);
        assert_eq!(m.project_id.as_deref(), Some("p9"));

        // Already a project (default kind Builder): straight to the form, Normal, no AddProject.
        app.modal = None;
        app.outbox.clear();
        app.new_defaults.insert(
            "p9".into(),
            NewDefaults {
                kind: NewKind::Builder,
                ..NewDefaults::default()
            },
        );
        app.handle_key(key('N'));
        app.handle_key(key('N'));
        assert!(app.outbox.is_empty());
        let m = new_modal(&app);
        assert_eq!(m.page, NewPage::Form);
        assert_eq!(m.kind, NewKind::Normal);
        assert_eq!(m.focus, NewField::Title);
        assert_eq!(m.project_id.as_deref(), Some("p9"));
    }

    #[test]
    fn new_then_letter_then_new_still_filters() {
        let mut app = app_with_state();
        app.handle_key(key('N'));
        app.handle_key(key('x'));
        app.handle_key(key('N'));
        let m = new_modal(&app);
        assert_eq!(m.page, NewPage::Project);
        assert_eq!(m.projects.query.value(), "xN");
        assert!(app.outbox.is_empty());
    }

    #[test]
    fn new_remembers_choices_per_project() {
        let mut app = app_with_state();
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter));
        type_str(&mut app, "x");
        app.handle_key(code(KeyCode::Down)); // worktree
        app.handle_key(key(' ')); // off: the branch row goes away
        assert!(!new_modal(&app).fields().contains(&NewField::Branch));
        app.handle_key(code(KeyCode::Down)); // agent
        app.handle_key(code(KeyCode::Left)); // agy (wraps)
        app.handle_key(ctrl('s'));
        assert!(app.modal.is_none());
        assert!(matches!(&app.outbox[0],
            ClientMsg::CreateSession { worktree: false, branch: None, agent, .. } if agent == "agy"));
        // Saved for p1 and sent to the daemon.
        let d = app.new_defaults.get("p1").cloned().expect("defaults saved");
        assert!(!d.worktree);
        assert_eq!(d.agent.as_deref(), Some("agy"));
        app.tick(Instant::now() + Duration::from_secs(1));
        assert!(
            app.outbox.iter().any(
                |m| matches!(m, ClientMsg::UpdateUi(u) if u.new_defaults.get("p1") == Some(&d))
            )
        );
        // Next time the form starts from them; the title is not remembered.
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter));
        let m = new_modal(&app);
        assert!(!m.worktree);
        assert_eq!(m.agent_name(), Some("agy"));
        assert_eq!(m.title.value(), "");
        assert_eq!(m.kind, NewKind::Normal);
        // A fresh client loads them from the persisted UI state.
        let mut st = app.state.clone();
        st.ui = app.ui_state();
        let fresh = app_with(st);
        assert_eq!(fresh.new_defaults.get("p1"), Some(&d));
    }

    #[test]
    fn new_back_to_project_page_and_switch() {
        let mut app = app_with_state();
        // Another project with its own remembered choices: a builder request.
        let mut st = app.state.clone();
        let other = app.state.projects[0]
            .path
            .parent()
            .unwrap()
            .join("otherproj");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        st.projects.push(crate::model::Project {
            id: "p9".into(),
            name: "otherproj".into(),
            path: other,
            default_agent: "claude".into(),
        });
        app.handle_server(ServerMsg::State(st));
        app.new_defaults.insert(
            "p9".into(),
            NewDefaults {
                kind: NewKind::Builder,
                skip_review: true,
                reviewer: Some(RunReviewer::Syna),
                ..NewDefaults::default()
            },
        );
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter)); // shop
        type_str(&mut app, "Keep me");
        app.handle_key(code(KeyCode::Up)); // kind
        app.handle_key(code(KeyCode::Up)); // project
        assert_eq!(new_modal(&app).focus, NewField::Project);
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(new_modal(&app).page, NewPage::Project);
        app.handle_paste("otherproj");
        app.handle_key(code(KeyCode::Enter));
        let m = new_modal(&app);
        assert_eq!(m.page, NewPage::Form);
        assert_eq!(m.project_id.as_deref(), Some("p9"));
        assert_eq!(m.kind, NewKind::Builder);
        assert!(m.skip_review);
        assert_eq!(m.reviewer, RunReviewer::Syna);
        assert_eq!(m.focus, NewField::Request);
        assert_eq!(m.title.value(), "Keep me", "typed text survives");
        // Back to shop: its (default) choices again.
        app.handle_key(code(KeyCode::BackTab)); // review
        app.handle_key(code(KeyCode::BackTab)); // target
        app.handle_key(code(KeyCode::BackTab)); // kind
        app.handle_key(code(KeyCode::BackTab)); // project
        app.handle_key(code(KeyCode::Left));
        app.handle_paste("shop");
        app.handle_key(code(KeyCode::Enter));
        let m = new_modal(&app);
        assert_eq!(m.project_id.as_deref(), Some("p1"));
        assert_eq!(m.kind, NewKind::Normal);
        assert_eq!(m.focus, NewField::Kind, "the title is already filled in");
        // Esc closes the whole dialog.
        app.handle_key(code(KeyCode::Esc));
        assert!(app.modal.is_none());
    }

    #[test]
    fn new_kind_switch_shows_builder_fields() {
        let mut app = app_with_state();
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(code(KeyCode::BackTab)); // kind
        app.handle_key(code(KeyCode::Left));
        let m = new_modal(&app);
        assert_eq!(m.kind, NewKind::Builder);
        // No branch checked out in the fake repo: no workspace choice.
        assert_eq!(
            m.fields(),
            vec![
                NewField::Project,
                NewField::Kind,
                NewField::Target,
                NewField::Review,
                NewField::Reviewer,
                NewField::FollowUps,
                NewField::Request
            ]
        );
        // The reviewer cycles, and is hidden when review is skipped.
        app.handle_key(code(KeyCode::Down)); // target
        app.handle_key(code(KeyCode::Down)); // review
        app.handle_key(code(KeyCode::Down)); // reviewer
        assert_eq!(new_modal(&app).focus, NewField::Reviewer);
        app.handle_key(code(KeyCode::Right));
        assert_eq!(new_modal(&app).reviewer, RunReviewer::Syna);
        assert_eq!(new_modal(&app).defaults().reviewer, Some(RunReviewer::Syna));
        app.handle_key(code(KeyCode::Right));
        assert_eq!(new_modal(&app).reviewer, RunReviewer::Builtin);
        app.handle_key(code(KeyCode::Down)); // follow-ups
        assert_eq!(new_modal(&app).focus, NewField::FollowUps);
        app.handle_key(code(KeyCode::Right));
        assert!(new_modal(&app).approve_findings);
        assert_eq!(new_modal(&app).defaults().approve_findings, Some(true));
        app.handle_key(code(KeyCode::Up)); // reviewer
        app.handle_key(code(KeyCode::Up)); // review
        app.handle_key(key(' '));
        assert!(!new_modal(&app).fields().contains(&NewField::Reviewer));
        assert!(!new_modal(&app).fields().contains(&NewField::FollowUps));
        app.handle_key(key(' '));
        app.handle_key(code(KeyCode::Up));
        app.handle_key(code(KeyCode::Up)); // kind
        app.handle_key(key(' '));
        assert_eq!(new_modal(&app).kind, NewKind::Normal);
        // S is not bound.
        app.handle_key(code(KeyCode::Esc));
        app.handle_key(key('S'));
        assert!(app.modal.is_none());
    }

    #[test]
    fn new_required_fields() {
        let mut app = app_with_state();
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(code(KeyCode::Tab)); // worktree
        app.handle_key(ctrl('s'));
        let m = new_modal(&app);
        assert_eq!(m.focus, NewField::Title);
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("title"))
        );
        assert!(app.outbox.is_empty());
        // Builder: the request is required.
        app.handle_key(code(KeyCode::Up)); // kind
        app.handle_key(code(KeyCode::Left));
        app.handle_key(code(KeyCode::Up)); // project
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(new_modal(&app).focus, NewField::Request);
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("Describe the request"))
        );
        assert!(app.outbox.is_empty());
        assert!(app.new_defaults.is_empty());
    }

    #[test]
    fn new_session_on_existing_branch() {
        let mut app = app_with_state();
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter));
        type_str(&mut app, "Review");
        // The fake project isn't a real repo; give the chooser some branches.
        {
            use crate::git::Branch;
            let m = new_modal_mut(&mut app);
            m.branch = BranchChooser::new(
                "mimir/review",
                vec![
                    Branch::local("feature/a"),
                    Branch::remote("origin/feature/b"),
                ],
            );
        }
        app.handle_key(code(KeyCode::Tab)); // worktree
        app.handle_key(code(KeyCode::Tab)); // branch
        type_str(&mut app, "fb");
        app.handle_key(code(KeyCode::Down));
        app.handle_key(code(KeyCode::Enter)); // to the agent row
        assert_eq!(new_modal(&app).focus, NewField::Agent);
        app.handle_key(code(KeyCode::Enter)); // default agent: submit
        assert!(matches!(&app.outbox[0],
            ClientMsg::CreateSession { worktree: true, branch: Some(b), .. } if b == "origin/feature/b"));
    }

    #[test]
    fn new_session_on_branch_checked_out_somewhere() {
        use crate::git::Branch;
        let mut app = app_with_state();
        let project_dir = app.state.projects[0].path.clone();
        let start = |app: &mut App| {
            app.outbox.clear();
            app.handle_key(key('N'));
            app.handle_key(code(KeyCode::Enter));
            type_str(app, "Docs");
            new_modal_mut(app).branch = BranchChooser::new(
                "mimir/docs",
                vec![
                    Branch {
                        checked_out: Some(project_dir.clone()),
                        ..Branch::local("docs-cleanup")
                    },
                    Branch {
                        checked_out: Some("/elsewhere".into()),
                        ..Branch::local("busy")
                    },
                ],
            );
            app.handle_key(code(KeyCode::Tab)); // worktree: yes
            app.handle_key(code(KeyCode::Tab)); // branch
        };
        // Checked out in the project folder: the session runs there, without a worktree.
        start(&mut app);
        type_str(&mut app, "docs-cleanup");
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(code(KeyCode::Enter)); // default agent
        assert!(matches!(
            &app.outbox[0],
            ClientMsg::CreateSession {
                worktree: false,
                branch: None,
                ..
            }
        ));

        // Checked out in some other worktree: refused, focus stays on the branch.
        start(&mut app);
        type_str(&mut app, "busy");
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(new_modal(&app).focus, NewField::Branch);
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.error && n.text.contains("/elsewhere"))
        );
        // Submitting from elsewhere also refuses and brings the branch back into focus.
        app.handle_key(code(KeyCode::Tab));
        app.handle_key(ctrl('s'));
        assert_eq!(new_modal(&app).focus, NewField::Branch);
        assert!(app.outbox.is_empty());
    }

    #[test]
    fn start_session_in_discovered_folder() {
        let root = std::env::temp_dir().join(format!("mimir-client-root-{}", std::process::id()));
        std::fs::create_dir_all(root.join("whateverproject")).unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        let mut app = app_with_state();
        app.projects_dirs = vec![root.display().to_string()];
        app.handle_key(key('N'));
        type_str(&mut app, "whateverpro");
        app.handle_key(code(KeyCode::Enter));
        assert!(app.modal.is_none());
        let path = match &app.outbox[0] {
            ClientMsg::AddProject { path, .. } => path.clone(),
            m => panic!("unexpected {m:?}"),
        };
        assert_eq!(path, root.join("whateverproject"));
        // Daemon reports the new project -> the dialog reopens on its form.
        let mut st = app.state.clone();
        st.projects.push(crate::model::Project {
            id: "pnew".into(),
            name: "whateverproject".into(),
            path,
            default_agent: "claude".into(),
        });
        app.handle_server(ServerMsg::State(st));
        let m = new_modal(&app);
        assert_eq!(m.page, NewPage::Form);
        assert_eq!(m.focus, NewField::Title);
        assert_eq!(m.project_id.as_deref(), Some("pnew"));
        // Not a git repo -> no worktree or branch rows.
        assert_eq!(
            m.fields(),
            vec![
                NewField::Project,
                NewField::Kind,
                NewField::Title,
                NewField::Agent
            ]
        );
        type_str(&mut app, "do it");
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(new_modal(&app).focus, NewField::Agent);
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::CreateSession { worktree: false, branch: None, project_id, .. }) if project_id == "pnew"));
        // A builder request there is refused.
        app.handle_key(key('N'));
        type_str(&mut app, "whateverpro");
        app.handle_key(code(KeyCode::Enter));
        app.outbox.clear();
        app.handle_key(code(KeyCode::Up)); // kind
        app.handle_key(code(KeyCode::Left));
        app.handle_key(ctrl('s'));
        assert!(matches!(app.modal, Some(Modal::New(_))));
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("git repository"))
        );
        assert!(app.outbox.is_empty());
    }

    #[test]
    fn switcher_hides_archived_sessions() {
        let mut app = app_with_state();
        app.show_archived = true;
        let mut st = app.state.clone();
        st.sessions
            .iter_mut()
            .find(|s| s.id == "s2")
            .unwrap()
            .archived = true;
        app.handle_server(ServerMsg::State(st));
        app.handle_key(key('/'));
        match &app.modal {
            Some(Modal::Switcher(p)) => {
                assert!(p.items.iter().all(|(_, id)| id != "s2"));
                assert!(p.items.iter().any(|(_, id)| id == "s1"));
                assert!(p.items.iter().any(|(_, id)| id == "s3"));
            }
            _ => panic!("switcher not open"),
        }
    }

    #[test]
    fn archiving_selected_session_moves_to_neighbour() {
        let mut app = app_with_state();
        app.handle_key(key('j')); // s2
        assert_eq!(app.sel, Some(Sel::Session("s2".into())));
        let mut st = app.state.clone();
        st.sessions
            .iter_mut()
            .find(|s| s.id == "s2")
            .unwrap()
            .archived = true;
        app.handle_server(ServerMsg::State(st));
        // The row below (api's s3) took its place, not the top of the list.
        assert_eq!(app.sel, Some(Sel::Session("s3".into())));
    }

    #[test]
    fn archiving_last_session_moves_to_the_one_above() {
        let mut app = app_with_state();
        app.sel = Some(Sel::Session("s3".into()));
        let mut st = app.state.clone();
        st.sessions
            .iter_mut()
            .find(|s| s.id == "s3")
            .unwrap()
            .archived = true;
        app.handle_server(ServerMsg::State(st));
        assert_eq!(app.sel, Some(Sel::Session("s2".into())));
    }

    #[test]
    fn visible_selection_survives_state_updates() {
        let mut app = app_with_state();
        app.sel = Some(Sel::Session("s2".into()));
        let mut st = app.state.clone();
        st.sessions
            .iter_mut()
            .find(|s| s.id == "s3")
            .unwrap()
            .archived = true;
        app.handle_server(ServerMsg::State(st));
        assert_eq!(app.sel, Some(Sel::Session("s2".into())));
    }

    #[test]
    fn archiving_selected_run_moves_to_neighbour_not_board() {
        let mut app = app_with(crate::sidebar::tests::factory_state());
        let r = app
            .state
            .runs
            .iter()
            .find(|r| r.id.starts_with("r4"))
            .unwrap()
            .id
            .clone();
        app.sel = Some(Sel::Run(r.clone()));
        let prev = app.rows();
        let idx = sidebar::row_index(&prev, &Sel::Run(r.clone())).unwrap();
        let mut st = app.state.clone();
        st.runs.iter_mut().find(|x| x.id == r).unwrap().archived = true;
        app.handle_server(ServerMsg::State(st));
        let rows = app.rows();
        assert!(sidebar::row_index(&rows, &Sel::Run(r)).is_none());
        let sel = app.sel.clone().unwrap();
        assert_ne!(sel, Sel::Board);
        let pos = sidebar::row_index(&rows, &sel).unwrap();
        assert!(
            pos + 1 >= idx && pos <= idx + 2,
            "sel {sel:?} at {pos}, was {idx}"
        );
    }

    #[test]
    fn archive_asks_about_worktree() {
        let mut app = app_with_state();
        app.handle_key(key('j')); // s2 has a worktree
        app.outbox.clear();
        app.handle_key(key('X'));
        app.handle_key(key('y'));
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        app.handle_key(code(KeyCode::Enter)); // default No
        assert!(matches!(&app.outbox[0],
            ClientMsg::Archive { session_id, remove_worktree: false } if session_id == "s2"));
    }

    #[test]
    fn n_jumps_to_waiting_session() {
        let mut app = app_with_state();
        // s1 is the only waiting session; from s2, n jumps back to it.
        app.handle_key(key('j'));
        app.handle_key(key('n'));
        assert_eq!(app.sel, Some(Sel::Session("s1".into())));
    }

    #[test]
    fn collapse_and_diff_pane() {
        let mut app = app_with_state();
        app.handle_key(key('z'));
        app.handle_key(key('a'));
        assert_eq!(app.sel, Some(Sel::Project("p1".into())));
        assert!(app.attached.is_none());
        app.handle_key(key(' '));
        assert_eq!(app.sel, Some(Sel::Session("s1".into())));

        app.outbox.clear();
        app.handle_key(key('d'));
        assert!(matches!(
            &app.outbox[0],
            ClientMsg::AddPane {
                pane: NewPane::Shell,
                ..
            }
        ));
        let mut st = app.state.clone();
        st.sessions[0]
            .panes
            .push(crate::sidebar::tests::pane("new", Status::Idle, None));
        app.handle_server(ServerMsg::State(st));
        assert!(
            app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::Input { pane_id, data }
            if pane_id == "new" && data == DIFF_CMD.as_bytes()))
        );
        assert_eq!(app.attached.as_deref(), Some("new"));
    }

    #[test]
    fn output_and_scroll() {
        let mut app = app_with_state();
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: b"hello".to_vec(),
        });
        app.handle_server(ServerMsg::Output {
            pane_id: "s1-p1".into(),
            data: b" world".to_vec(),
        });
        app.handle_server(ServerMsg::Output {
            pane_id: "other".into(),
            data: b"XXX".to_vec(),
        });
        assert!(app.parser.screen().contents().starts_with("hello world"));
        for i in 0..100 {
            app.handle_server(ServerMsg::Output {
                pane_id: "s1-p1".into(),
                data: format!("\r\nline {i}").into_bytes(),
            });
        }
        app.handle_key(ctrl('u'));
        assert!(app.scroll > 0);
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn synchronized_output_defers_drawing() {
        let out = |data: &[u8]| ServerMsg::Output {
            pane_id: "s1-p1".into(),
            data: data.to_vec(),
        };
        let mut app = app_with_state();
        app.take_pane_output();
        let now = Instant::now();
        assert_eq!(app.pane_sync_pending(now), None);

        // Begin a synchronized update: drawing waits, at most until the cap.
        app.handle_server(out(b"\x1b[?2026h\x1b[2Jhalf"));
        assert!(app.take_pane_output());
        assert!(!app.take_pane_output());
        let deadline = app.pane_sync_pending(Instant::now()).expect("sync pending");
        assert!(deadline <= Instant::now() + crate::sync::SYNC_CAP);
        // The cap expires it even if the update never ends.
        assert_eq!(app.pane_sync_pending(deadline), None);
        // A second begin doesn't push the deadline out.
        app.handle_server(out(b"\x1b[?2026h"));
        assert_eq!(app.pane_sync_pending(Instant::now()), Some(deadline));

        // Ending it (also combined with other modes) clears it.
        app.handle_server(out(b"frame\x1b[?25;2026l"));
        assert_eq!(app.pane_sync_pending(Instant::now()), None);
        // Other private modes don't touch it.
        app.handle_server(out(b"\x1b[?2004h\x1b[?1049h"));
        assert_eq!(app.pane_sync_pending(Instant::now()), None);

        // A snapshot starts a fresh parser, which isn't in an update.
        app.handle_server(out(b"\x1b[?2026h"));
        assert!(app.pane_sync_pending(Instant::now()).is_some());
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: b"hello".to_vec(),
        });
        assert_eq!(app.pane_sync_pending(Instant::now()), None);
        // Output for other panes is ignored.
        app.take_pane_output();
        app.handle_server(ServerMsg::Output {
            pane_id: "other".into(),
            data: b"\x1b[?2026h".to_vec(),
        });
        assert!(!app.take_pane_output());
        assert_eq!(app.pane_sync_pending(Instant::now()), None);
    }

    fn wheel(up: bool, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: if up {
                MouseEventKind::ScrollUp
            } else {
                MouseEventKind::ScrollDown
            },
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn mouse_wheel_scrolls_pane() {
        let mut app = app_with_state();
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: vec![],
        });
        for i in 0..100 {
            app.handle_server(ServerMsg::Output {
                pane_id: "s1-p1".into(),
                data: format!("\r\nline {i}").into_bytes(),
            });
        }
        // Over the sidebar: ignored.
        app.handle_mouse(wheel(true, 0, 5));
        assert_eq!(app.scroll, 0);
        // Over the pane: scrolls, in insert mode too.
        app.mode = Mode::Insert;
        app.handle_mouse(wheel(true, 80, 10));
        app.handle_mouse(wheel(true, 80, 10));
        assert_eq!(app.scroll, 2 * WHEEL_LINES);
        app.handle_mouse(wheel(false, 80, 10));
        assert_eq!(app.scroll, WHEEL_LINES);
        // Typing returns to the live view.
        app.handle_key(key('x'));
        assert_eq!(app.scroll, 0);
        assert!(
            app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::Input { data, .. } if data == b"x"))
        );
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn compact_targets_idle_claude_panes() {
        let mut app = app_with_state();
        // fake_state: s1 (claude, Waiting), s2 (claude Working + shell), s3 (claude Idle),
        // s4 archived (claude Exited). Selected: s1.
        app.handle_key(key('c'));
        assert!(app.outbox.is_empty());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("1 busy, skipped")
        );

        app.handle_key(key('C'));
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        assert!(
            !app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::Compact { .. }))
        );
        app.handle_key(key('y'));
        let ids: Vec<Id> = app
            .outbox
            .iter()
            .filter_map(|m| match m {
                ClientMsg::Compact { pane_ids } => Some(pane_ids.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(ids, ["s3-p1"]);
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("Compacting 1 pane (2 busy, skipped)")
        );
    }

    #[test]
    fn compact_all_enter_and_esc_cancel() {
        for k in [KeyCode::Enter, KeyCode::Esc] {
            let mut app = app_with_state();
            app.handle_key(key('C'));
            assert!(matches!(app.modal, Some(Modal::Confirm(_))));
            app.handle_key(KeyEvent::new(k, KeyModifiers::NONE));
            assert!(app.modal.is_none());
            assert!(
                !app.outbox
                    .iter()
                    .any(|m| matches!(m, ClientMsg::Compact { .. }))
            );
        }
    }

    #[test]
    fn drag_selects_and_copies() {
        let mut app = app_with_state();
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: b"hello world\r\nsecond line".to_vec(),
        });
        let t = crate::ui::layout(
            ratatui::layout::Rect::new(0, 0, 120, 40),
            Some(crate::ui::SIDEBAR_WIDTH),
        )
        .term;
        let left = MouseButton::Left;
        app.handle_mouse(mouse(MouseEventKind::Down(left), t.x + 6, t.y));
        app.handle_mouse(mouse(MouseEventKind::Drag(left), t.x + 2, t.y + 1));
        assert_eq!(app.selection.unwrap().bounds(), ((0, 6), (1, 2)));
        app.handle_mouse(mouse(MouseEventKind::Up(left), t.x + 2, t.y + 1));
        assert_eq!(app.clipboard.take().as_deref(), Some("world\nsec"));
        assert!(app.selection.is_some(), "highlight stays after copying");

        // A plain click clears it and copies nothing.
        app.handle_mouse(mouse(MouseEventKind::Down(left), t.x + 1, t.y));
        app.handle_mouse(mouse(MouseEventKind::Up(left), t.x + 1, t.y));
        assert!(app.selection.is_none());
        assert!(app.clipboard.is_none());

        // Clicks outside the pane don't start a selection.
        app.handle_mouse(mouse(MouseEventKind::Down(left), 0, 0));
        assert!(app.selection.is_none());
    }

    /// The pane area and a click helper at explicit times.
    fn pane_term() -> ratatui::layout::Rect {
        crate::ui::layout(
            ratatui::layout::Rect::new(0, 0, 120, 40),
            Some(crate::ui::SIDEBAR_WIDTH),
        )
        .term
    }

    fn click_at(app: &mut App, col: u16, row: u16, now: Instant) {
        let t = pane_term();
        let left = MouseButton::Left;
        app.handle_mouse_at(mouse(MouseEventKind::Down(left), t.x + col, t.y + row), now);
        app.handle_mouse_at(mouse(MouseEventKind::Up(left), t.x + col, t.y + row), now);
    }

    #[test]
    fn double_click_selects_word() {
        let mut app = app_with_state();
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: b"see src/a.rs:12 now, ok".to_vec(),
        });
        let t0 = Instant::now();
        click_at(&mut app, 6, 0, t0);
        assert!(app.selection.is_none());
        assert!(app.clipboard.is_none());
        click_at(&mut app, 6, 0, t0 + Duration::from_millis(150));
        // ':' isn't a word char, '/' and '.' are.
        assert_eq!(app.clipboard.take().as_deref(), Some("src/a.rs"));
        assert_eq!(app.selection.unwrap().bounds(), ((0, 4), (0, 11)));
        // Double-clicking punctuation selects just that run.
        let t1 = t0 + Duration::from_secs(5);
        click_at(&mut app, 19, 0, t1);
        click_at(&mut app, 19, 0, t1 + Duration::from_millis(100));
        assert_eq!(app.clipboard.take().as_deref(), Some(","));
    }

    #[test]
    fn triple_click_selects_line() {
        let mut app = app_with_state();
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: b"hello world\r\nsecond line".to_vec(),
        });
        let t0 = Instant::now();
        click_at(&mut app, 2, 1, t0);
        click_at(&mut app, 2, 1, t0 + Duration::from_millis(100));
        assert_eq!(app.clipboard.take().as_deref(), Some("second"));
        // Within a cell of the previous click still counts.
        click_at(&mut app, 3, 1, t0 + Duration::from_millis(200));
        assert_eq!(app.clipboard.take().as_deref(), Some("second line"));
        assert_eq!(app.selection.unwrap().bounds(), ((1, 0), (1, 10)));
        // A fourth click starts over as a single click.
        click_at(&mut app, 3, 1, t0 + Duration::from_millis(300));
        assert!(app.selection.is_none());
    }

    #[test]
    fn slow_second_click_is_a_new_single_click() {
        let mut app = app_with_state();
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: b"hello world".to_vec(),
        });
        let t0 = Instant::now();
        click_at(&mut app, 2, 0, t0);
        click_at(&mut app, 2, 0, t0 + Duration::from_millis(600));
        assert!(app.selection.is_none());
        assert!(app.clipboard.is_none());
        // Far apart clicks don't combine either.
        click_at(&mut app, 8, 0, t0 + Duration::from_millis(700));
        assert!(app.selection.is_none());
    }

    #[test]
    fn word_and_line_drags_extend_by_unit() {
        let mut app = app_with_state();
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: b"alpha beta gamma\r\ndelta epsilon".to_vec(),
        });
        let t = pane_term();
        let left = MouseButton::Left;
        let t0 = Instant::now();
        // Double-click "beta", drag right into "gamma".
        click_at(&mut app, 7, 0, t0);
        let t1 = t0 + Duration::from_millis(100);
        app.handle_mouse_at(mouse(MouseEventKind::Down(left), t.x + 7, t.y), t1);
        assert_eq!(app.clipboard.take().as_deref(), Some("beta"));
        app.handle_mouse_at(mouse(MouseEventKind::Drag(left), t.x + 12, t.y), t1);
        assert_eq!(app.selection.unwrap().bounds(), ((0, 6), (0, 15)));
        // Back left past the anchor into "alpha": the anchor word stays selected.
        app.handle_mouse_at(mouse(MouseEventKind::Drag(left), t.x + 1, t.y), t1);
        assert_eq!(app.selection.unwrap().bounds(), ((0, 0), (0, 9)));
        app.handle_mouse_at(mouse(MouseEventKind::Up(left), t.x + 1, t.y), t1);
        assert_eq!(app.clipboard.take().as_deref(), Some("alpha beta"));

        // Triple-click line 1, drag up to line 0: both whole lines.
        let t2 = t0 + Duration::from_secs(5);
        click_at(&mut app, 3, 1, t2);
        click_at(&mut app, 3, 1, t2);
        app.handle_mouse_at(mouse(MouseEventKind::Down(left), t.x + 3, t.y + 1), t2);
        app.handle_mouse_at(mouse(MouseEventKind::Drag(left), t.x + 9, t.y), t2);
        app.handle_mouse_at(mouse(MouseEventKind::Up(left), t.x + 9, t.y), t2);
        assert_eq!(app.selection.unwrap().bounds(), ((0, 0), (1, 12)));
        assert_eq!(
            app.clipboard.take().as_deref(),
            Some("alpha beta gamma\ndelta epsilon")
        );
    }

    #[test]
    fn double_click_wide_chars() {
        let mut app = app_with_state();
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: "ab 日本語 x".as_bytes().to_vec(),
        });
        let t0 = Instant::now();
        // Column 4 is the continuation of 日 (cols 3-4).
        click_at(&mut app, 4, 0, t0);
        click_at(&mut app, 4, 0, t0 + Duration::from_millis(100));
        assert_eq!(app.selection.unwrap().bounds(), ((0, 3), (0, 8)));
        assert_eq!(app.clipboard.take().as_deref(), Some("日本語"));
    }

    #[test]
    fn review_picker_starts_builtin_reviewer() {
        let mut app = app_with_state();
        app.run_action(Action::Review);
        let Some(Modal::NewPane { picker, .. }) = &app.modal else {
            panic!("no review picker")
        };
        assert_eq!(picker.title, "Review with");
        app.handle_key(code(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert!(
            matches!(&app.outbox[..], [ClientMsg::AddPane { session_id, pane: NewPane::Review(ReviewTool::Builtin) }]
            if session_id == "s1")
        );
        // The new pane gets focused once it shows up.
        let mut st = app.state.clone();
        st.sessions[0]
            .panes
            .push(crate::sidebar::tests::pane("rev", Status::Idle, None));
        app.handle_server(ServerMsg::State(st));
        assert_eq!(app.attached.as_deref(), Some("rev"));
    }

    #[test]
    fn sidebar_keys_resize_and_clamp() {
        use crate::ui::{SIDEBAR_MIN_WIDTH, SIDEBAR_WIDTH};
        let mut app = app_with_state();
        let pane_w = app.pane_size.0;
        app.handle_key(key('>'));
        assert_eq!(app.sidebar_width, SIDEBAR_WIDTH + SIDEBAR_STEP);
        assert_eq!(app.pane_size.0, pane_w - SIDEBAR_STEP);
        assert!(
            app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::Resize { .. }))
        );
        assert!(app.ui_dirty.is_some());
        app.handle_key(key('<'));
        app.handle_key(key('<'));
        assert_eq!(app.sidebar_width, SIDEBAR_WIDTH - SIDEBAR_STEP);
        for _ in 0..50 {
            app.handle_key(key('<'));
        }
        assert_eq!(app.sidebar_width, SIDEBAR_MIN_WIDTH);
        for _ in 0..100 {
            app.handle_key(key('>'));
        }
        // 120 columns: the right side keeps 20.
        assert_eq!(app.sidebar_width, 99);
        assert_eq!(app.pane_size.0, 20);
        // A hidden sidebar reappears on a resize key.
        app.handle_key(key('b'));
        assert!(!app.show_sidebar);
        app.handle_key(key('<'));
        assert!(app.show_sidebar);
        assert_eq!(app.sidebar_width, 99);
    }

    #[test]
    fn dragging_sidebar_border_resizes() {
        let mut app = app_with_state();
        let left = MouseButton::Left;
        let border = crate::ui::SIDEBAR_WIDTH; // last column of the sidebar area
        app.handle_mouse(mouse(MouseEventKind::Down(left), border, 10));
        assert!(app.sidebar_drag);
        assert!(app.selection.is_none());
        app.outbox.clear();
        app.handle_mouse(mouse(MouseEventKind::Drag(left), 50, 12));
        assert_eq!(app.sidebar_width, 50);
        assert_eq!(app.pane_size.0, 120 - 51);
        assert!(
            app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::Resize { cols: 69, .. }))
        );
        assert!(app.selection.is_none());
        app.handle_mouse(mouse(MouseEventKind::Drag(left), 3, 12));
        assert_eq!(app.sidebar_width, crate::ui::SIDEBAR_MIN_WIDTH);
        app.handle_mouse(mouse(MouseEventKind::Up(left), 3, 12));
        assert!(!app.sidebar_drag);
        assert!(app.ui_dirty.is_some());
        assert!(app.selection.is_none());
        // Dragging elsewhere doesn't resize.
        app.handle_mouse(mouse(MouseEventKind::Down(left), 5, 10));
        app.handle_mouse(mouse(MouseEventKind::Drag(left), 40, 10));
        assert!(!app.sidebar_drag);
        assert_eq!(app.sidebar_width, crate::ui::SIDEBAR_MIN_WIDTH);
    }

    #[test]
    fn sidebar_drag_works_without_a_pane() {
        let mut app = app_with(crate::sidebar::tests::factory_state());
        app.attached = None;
        let left = MouseButton::Left;
        app.handle_mouse(mouse(
            MouseEventKind::Down(left),
            crate::ui::SIDEBAR_WIDTH,
            3,
        ));
        app.handle_mouse(mouse(MouseEventKind::Drag(left), 40, 3));
        app.handle_mouse(mouse(MouseEventKind::Up(left), 40, 3));
        assert_eq!(app.sidebar_width, 40);
    }

    #[test]
    fn sidebar_width_round_trips() {
        let mut app = app_with_state();
        assert_eq!(app.ui_state().sidebar_width, None);
        app.handle_key(key('>'));
        let ui = app.ui_state();
        assert_eq!(
            ui.sidebar_width,
            Some(crate::ui::SIDEBAR_WIDTH + SIDEBAR_STEP)
        );
        let mut st = fake_state();
        st.ui = ui;
        let app2 = app_with(st);
        assert_eq!(app2.sidebar_width, crate::ui::SIDEBAR_WIDTH + SIDEBAR_STEP);
        assert_eq!(app2.pane_size, app.pane_size);
    }

    #[test]
    fn mouse_wheel_forwarded_to_mouse_aware_pane() {
        let mut app = app_with_state();
        // App enables button tracking + SGR encoding.
        app.handle_server(ServerMsg::Snapshot {
            pane_id: "s1-p1".into(),
            data: b"\x1b[?1000h\x1b[?1006h".to_vec(),
        });
        app.outbox.clear();
        let term = crate::ui::layout(
            ratatui::layout::Rect::new(0, 0, 120, 40),
            Some(crate::ui::SIDEBAR_WIDTH),
        )
        .term;
        app.handle_mouse(wheel(true, term.x + 4, term.y + 2));
        assert_eq!(app.scroll, 0);
        assert!(
            app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::Input { data, .. } if data == b"\x1b[<64;5;3M"))
        );
    }

    #[test]
    fn quit_variants() {
        let mut app = app_with_state();
        app.handle_key(key('Q'));
        app.handle_key(code(KeyCode::Esc));
        assert!(!app.quit);
        app.handle_key(key('Q'));
        app.handle_key(key('y'));
        assert!(app.quit);
        assert!(matches!(app.outbox.last(), Some(ClientMsg::Shutdown)));
    }

    #[test]
    fn palette_runs_action() {
        let mut app = app_with_state();
        app.handle_key(key(':'));
        type_str(&mut app, "help");
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Help { .. })));
    }

    #[test]
    fn help_filters_as_you_type() {
        let mut app = app_with_state();
        app.run_action(Action::Help);
        type_str(&mut app, "quit");
        let Some(Modal::Help { query, scroll }) = &app.modal else {
            panic!("help closed")
        };
        assert_eq!((query.value().as_str(), *scroll), ("quit", 0));
        app.handle_key(code(KeyCode::Down));
        app.handle_key(code(KeyCode::Down));
        assert!(matches!(&app.modal, Some(Modal::Help { scroll: 2, .. })));
        app.handle_key(code(KeyCode::Backspace));
        let Some(Modal::Help { query, scroll }) = &app.modal else {
            panic!("help closed")
        };
        assert_eq!((query.value().as_str(), *scroll), ("qui", 0));
        app.handle_key(code(KeyCode::Esc));
        let Some(Modal::Help { query, .. }) = &app.modal else {
            panic!("esc with a query closed help")
        };
        assert_eq!(query.value(), "");
        app.handle_key(code(KeyCode::Esc));
        assert!(app.modal.is_none());
        app.run_action(Action::Help);
        app.handle_paste("approve\nx");
        let Some(Modal::Help { query, .. }) = &app.modal else {
            panic!("help closed")
        };
        assert_eq!(query.value(), "approve x");
        app.handle_key(code(KeyCode::Enter));
        assert!(app.modal.is_none());
    }

    #[test]
    fn tilde_expansion() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            crate::config::expand_tilde("~/x"),
            PathBuf::from(&home).join("x")
        );
        assert_eq!(crate::config::expand_tilde("/abs"), PathBuf::from("/abs"));
    }
}
