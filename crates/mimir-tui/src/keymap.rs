//! Normal-mode actions, their default keys, and key-spec parsing.
//!
//! Key specs are strings such as `j`, `J`, `ctrl-u`, `ctrl-space`, `alt-x`, `enter`, `f5`.
//! A binding may be a sequence separated by spaces, e.g. `z a`. Users override
//! bindings in `config.toml` under `[keys]` (`action = "key"`, several keys separated by `,`).

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashMap;
use std::fmt;

/// Where an action applies. Lookups try the current screen's context chain (see
/// `Ctx::chain`) so the same key can mean different things on different screens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ctx {
    Global,
    /// The pane view (manual sessions, or an attached run pane).
    Session,
    Board,
    Run,
    Intake,
    Gate,
    /// A hub session's overview.
    Hub,
    /// The plan usage view.
    Usage,
    /// The settings page.
    Settings,
}

impl Ctx {
    pub const ALL: [Ctx; 9] = [
        Ctx::Global,
        Ctx::Session,
        Ctx::Board,
        Ctx::Run,
        Ctx::Intake,
        Ctx::Gate,
        Ctx::Hub,
        Ctx::Usage,
        Ctx::Settings,
    ];

    /// Contexts consulted (in order) when this screen is shown. Intake and Gate inherit the
    /// run actions they don't override (pause, abort, message, attach orchestrator, …).
    pub fn chain(self) -> &'static [Ctx] {
        match self {
            Ctx::Global => &[Ctx::Global],
            Ctx::Session => &[Ctx::Session, Ctx::Global],
            Ctx::Board => &[Ctx::Board, Ctx::Global],
            Ctx::Run => &[Ctx::Run, Ctx::Global],
            Ctx::Intake => &[Ctx::Intake, Ctx::Run, Ctx::Global],
            Ctx::Gate => &[Ctx::Gate, Ctx::Run, Ctx::Global],
            Ctx::Hub => &[Ctx::Hub, Ctx::Global],
            Ctx::Usage => &[Ctx::Usage, Ctx::Global],
            Ctx::Settings => &[Ctx::Settings, Ctx::Global],
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Ctx::Global => "Global",
            Ctx::Session => "Sessions and panes",
            Ctx::Board => "Board (overview)",
            Ctx::Run => "Run",
            Ctx::Intake => "Intake",
            Ctx::Gate => "Create PR (gate)",
            Ctx::Hub => "Hub (overview)",
            Ctx::Usage => "Usage",
            Ctx::Settings => "Settings",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    // Global
    SelectNext,
    SelectPrev,
    NextProject,
    PrevProject,
    /// New session or builder request (one dialog).
    New,
    Switcher,
    Palette,
    NextWaiting,
    GotoProject(u8),
    GotoBoard,
    GotoUsage,
    GotoSettings,
    Back,
    ToggleArchived,
    ToggleCollapse,
    CompactAll,
    ToggleSidebar,
    SidebarNarrower,
    SidebarWider,
    Help,
    Quit,
    QuitDaemon,
    // Session (pane view)
    Focus,
    NewPane,
    Pane(u8),
    NextPane,
    PrevPane,
    ClosePane,
    Diff,
    Review,
    Archive,
    RestartPane,
    Compact,
    ScrollUp,
    ScrollDown,
    MakeHub,
    // Board
    BoardView(u8),
    BoardDown,
    BoardUp,
    BoardLeft,
    BoardRight,
    BoardOpen,
    BoardFilter,
    BoardLess,
    BoardMore,
    BoardNextView,
    BoardPrevView,
    // Run
    RunWorker(u8),
    RunAttach,
    RunLog,
    RunDiff,
    RunMessage,
    RunAnswer,
    RunQuestionPane,
    RunReviewer,
    RunOrchestrator,
    RunOverride,
    RunFullReview,
    RunOpenWorktree,
    RunPause,
    RunAbort,
    RunNextFinding,
    RunPrevFinding,
    RunPrevWorker,
    RunNextWorker,
    RunArchive,
    RunPlan,
    RunOptions,
    // Intake
    IntakeNext,
    IntakePrev,
    /// Pick option n (0 = a).
    IntakePick(u8),
    IntakeEdit,
    IntakeSubmit,
    IntakeAssume,
    IntakeReject,
    // Gate
    GateEdit,
    GateDiff,
    GateNote,
    GateApprove,
    GateSendBack,
    GateOptions,
    GateDraft,
    GateDiscard,
    // Hub
    HubOpen,
    HubCard(u8),
    HubNext,
    HubPrev,
    HubLeft,
    HubRight,
    HubOrchestrator,
    HubCloseChild,
    HubLog,
    HubDiff,
    HubArchive,
    // Usage
    RefreshUsage,
    // Settings
    SettingsEdit,
    SettingsReset,
}

/// Config names that used to be separate actions and now mean `new`.
const LEGACY_NEW: [&str; 2] = ["new_session", "new_run"];

/// Options a.. pickable with a key at intake.
pub const INTAKE_OPTIONS: u8 = 6;

impl Action {
    /// Every action, in help/palette order.
    pub fn all() -> Vec<Action> {
        use Action::*;
        let mut v = vec![
            SelectNext,
            SelectPrev,
            NextProject,
            PrevProject,
            New,
            Switcher,
            Palette,
            NextWaiting,
        ];
        v.extend((1..=9).map(GotoProject));
        v.extend([
            GotoBoard,
            GotoUsage,
            GotoSettings,
            Back,
            ToggleArchived,
            ToggleCollapse,
            CompactAll,
            ToggleSidebar,
            SidebarNarrower,
            SidebarWider,
            Help,
            Quit,
            QuitDaemon,
            Focus,
            NewPane,
        ]);
        v.extend((1..=9).map(Pane));
        v.extend([
            NextPane,
            PrevPane,
            ClosePane,
            Diff,
            Review,
            Archive,
            RestartPane,
            Compact,
            ScrollUp,
            ScrollDown,
            MakeHub,
        ]);
        v.extend((1..=4).map(BoardView));
        v.extend([
            BoardDown,
            BoardUp,
            BoardLeft,
            BoardRight,
            BoardOpen,
            BoardFilter,
            BoardLess,
            BoardMore,
            BoardNextView,
            BoardPrevView,
        ]);
        v.extend((1..=9).map(RunWorker));
        v.extend([
            RunAttach,
            RunLog,
            RunDiff,
            RunMessage,
            RunAnswer,
            RunQuestionPane,
            RunReviewer,
            RunOrchestrator,
            RunOverride,
            RunFullReview,
            RunOpenWorktree,
            RunPause,
            RunAbort,
            RunNextFinding,
            RunPrevFinding,
            RunPrevWorker,
            RunNextWorker,
            RunArchive,
            RunPlan,
            RunOptions,
            IntakeNext,
            IntakePrev,
        ]);
        v.extend((0..INTAKE_OPTIONS).map(IntakePick));
        v.extend([
            IntakeEdit,
            IntakeSubmit,
            IntakeAssume,
            IntakeReject,
            GateEdit,
            GateDiff,
            GateNote,
            GateApprove,
            GateSendBack,
            GateOptions,
            GateDraft,
            GateDiscard,
            HubOpen,
        ]);
        v.extend((1..=9).map(HubCard));
        v.extend([
            HubNext,
            HubPrev,
            HubLeft,
            HubRight,
            HubOrchestrator,
            HubCloseChild,
            HubLog,
            HubDiff,
            HubArchive,
            RefreshUsage,
            SettingsEdit,
            SettingsReset,
        ]);
        v
    }

    pub fn context(self) -> Ctx {
        use Action::*;
        match self {
            SelectNext | SelectPrev | NextProject | PrevProject | New | Switcher | Palette
            | NextWaiting | GotoProject(_) | GotoBoard | GotoUsage | GotoSettings | Back
            | ToggleArchived | ToggleCollapse | CompactAll | ToggleSidebar | SidebarNarrower
            | SidebarWider | Help | Quit | QuitDaemon => Ctx::Global,
            Focus | NewPane | Pane(_) | NextPane | PrevPane | ClosePane | Diff | Review
            | Archive | RestartPane | Compact | ScrollUp | ScrollDown | MakeHub => Ctx::Session,
            BoardView(_) | BoardDown | BoardUp | BoardLeft | BoardRight | BoardOpen
            | BoardFilter | BoardLess | BoardMore | BoardNextView | BoardPrevView => Ctx::Board,
            RunWorker(_) | RunAttach | RunLog | RunDiff | RunMessage | RunAnswer
            | RunQuestionPane | RunReviewer | RunOrchestrator | RunOverride | RunFullReview
            | RunOpenWorktree | RunPause | RunAbort | RunNextFinding | RunPrevFinding
            | RunPrevWorker | RunNextWorker | RunArchive | RunPlan | RunOptions => Ctx::Run,
            IntakeNext | IntakePrev | IntakePick(_) | IntakeEdit | IntakeSubmit | IntakeAssume
            | IntakeReject => Ctx::Intake,
            GateEdit | GateDiff | GateNote | GateApprove | GateSendBack | GateDraft
            | GateDiscard | GateOptions => Ctx::Gate,
            HubOpen | HubCard(_) | HubNext | HubPrev | HubLeft | HubRight | HubOrchestrator
            | HubCloseChild | HubLog | HubDiff | HubArchive => Ctx::Hub,
            RefreshUsage => Ctx::Usage,
            SettingsEdit | SettingsReset => Ctx::Settings,
        }
    }

    /// Numbered families (shown as one line in help).
    pub fn family(self) -> Option<(u8, &'static str, &'static str)> {
        match self {
            Action::GotoProject(n) => Some((n, "g 1-9", "Jump to project 1-9")),
            Action::Pane(n) => Some((n, "1-9", "Switch to pane 1-9")),
            Action::BoardView(n) => {
                Some((n, "1-4", "View: 1 kanban, 2 pipeline, 3 timeline, 4 lanes"))
            }
            Action::RunWorker(n) => Some((n, "1-9", "Focus worker n (again: attach to its pane)")),
            Action::HubCard(n) => Some((n, "1-9", "Focus card n (again: open it)")),
            Action::IntakePick(n) => Some((n + 1, "a-f", "Pick option a-f for this question")),
            _ => None,
        }
    }

    /// Config name (`[keys]` table key).
    pub fn name(self) -> String {
        use Action::*;
        let s = match self {
            SelectNext => "select_next",
            SelectPrev => "select_prev",
            NextProject => "next_project",
            PrevProject => "prev_project",
            New => "new",
            Switcher => "switcher",
            Palette => "palette",
            NextWaiting => "next_waiting",
            GotoProject(n) => return format!("goto_project_{n}"),
            GotoBoard => "goto_board",
            GotoUsage => "goto_usage",
            GotoSettings => "goto_settings",
            Back => "back",
            ToggleArchived => "toggle_archived",
            ToggleCollapse => "toggle_collapse",
            CompactAll => "compact_all",
            ToggleSidebar => "toggle_sidebar",
            SidebarNarrower => "sidebar_narrower",
            SidebarWider => "sidebar_wider",
            Help => "help",
            Quit => "quit",
            QuitDaemon => "quit_daemon",
            Focus => "focus",
            NewPane => "new_pane",
            Pane(n) => return format!("pane_{n}"),
            NextPane => "next_pane",
            PrevPane => "prev_pane",
            ClosePane => "close_pane",
            Diff => "diff",
            Review => "review",
            Archive => "archive",
            RestartPane => "restart_pane",
            Compact => "compact",
            ScrollUp => "scroll_up",
            ScrollDown => "scroll_down",
            MakeHub => "make_hub",
            BoardView(n) => return format!("board_view_{n}"),
            BoardDown => "board_down",
            BoardUp => "board_up",
            BoardLeft => "board_left",
            BoardRight => "board_right",
            BoardOpen => "board_open",
            BoardFilter => "board_filter",
            BoardLess => "board_less",
            BoardMore => "board_more",
            BoardNextView => "board_next_view",
            BoardPrevView => "board_prev_view",
            RunWorker(n) => return format!("run_worker_{n}"),
            RunAttach => "run_attach",
            RunLog => "run_log",
            RunDiff => "run_diff",
            RunMessage => "run_message",
            RunAnswer => "run_answer",
            RunQuestionPane => "run_question_pane",
            RunReviewer => "run_reviewer",
            RunOrchestrator => "run_orchestrator",
            RunOverride => "run_override",
            RunFullReview => "run_full_review",
            RunOpenWorktree => "run_open_worktree",
            RunPause => "run_pause",
            RunAbort => "run_abort",
            RunNextFinding => "run_next_finding",
            RunPrevFinding => "run_prev_finding",
            RunPrevWorker => "run_prev_worker",
            RunNextWorker => "run_next_worker",
            RunArchive => "run_archive",
            RunPlan => "run_plan",
            RunOptions => "run_options",
            IntakeNext => "intake_next",
            IntakePrev => "intake_prev",
            IntakePick(n) => return format!("intake_pick_{}", (b'a' + n) as char),
            IntakeEdit => "intake_edit",
            IntakeSubmit => "intake_submit",
            IntakeAssume => "intake_assume",
            IntakeReject => "intake_reject",
            GateEdit => "gate_edit",
            GateDiff => "gate_diff",
            GateNote => "gate_note",
            GateApprove => "gate_approve",
            GateSendBack => "gate_send_back",
            GateOptions => "gate_options",
            GateDraft => "gate_draft",
            GateDiscard => "gate_discard",
            HubOpen => "hub_open",
            HubCard(n) => return format!("hub_card_{n}"),
            HubNext => "hub_next",
            HubPrev => "hub_prev",
            HubLeft => "hub_left",
            HubRight => "hub_right",
            HubOrchestrator => "hub_orchestrator",
            HubCloseChild => "hub_close_child",
            HubLog => "hub_log",
            HubDiff => "hub_diff",
            HubArchive => "hub_archive",
            RefreshUsage => "refresh_usage",
            SettingsEdit => "settings_edit",
            SettingsReset => "settings_reset",
        };
        s.into()
    }

    pub fn description(self) -> String {
        use Action::*;
        let s = match self {
            SelectNext => "Select next item in the sidebar",
            SelectPrev => "Select previous item in the sidebar",
            NextProject => "Jump to next project",
            PrevProject => "Jump to previous project",
            New => "New session or builder request (twice: a session in the projects folder)",
            Switcher => "Fuzzy session switcher",
            Palette => "Command palette (runs, actions, commands)",
            NextWaiting => "Next item needing you (runs, then waiting sessions)",
            GotoProject(n) => return format!("Jump to project {n}"),
            GotoBoard => "Open the board (overview)",
            GotoUsage => "Open the usage view",
            GotoSettings => "Open the settings",
            Back => "Back (run pane → run, run → board)",
            ToggleArchived => "Show/hide archived sessions and finished runs",
            ToggleCollapse => "Collapse/expand project",
            CompactAll => "Compact Claude context (all sessions)",
            ToggleSidebar => "Toggle sidebar",
            SidebarNarrower => "Make the sidebar narrower",
            SidebarWider => "Make the sidebar wider",
            Help => "Help",
            Quit => "Detach (agents keep running)",
            QuitDaemon => "Quit and optionally stop daemon",
            Focus => "Focus pane (insert mode)",
            NewPane => "New pane (shell or agent)",
            Pane(n) => return format!("Switch to pane {n}"),
            NextPane => "Next pane",
            PrevPane => "Previous pane",
            ClosePane => "Close pane",
            Diff => "Open git diff in a new pane",
            Review => "Start a reviewer (built-in or syna)",
            Archive => "Archive / unarchive session (or its finished run)",
            RestartPane => "Restart exited pane",
            Compact => "Compact Claude context (this session)",
            ScrollUp => "Scroll pane up",
            ScrollDown => "Scroll pane down",
            MakeHub => "Turn this session into a hub (restarts and resumes its agent)",
            BoardView(n) => {
                let name = ["kanban", "pipeline + inbox", "timeline", "worker lanes"]
                    .get(n as usize - 1)
                    .unwrap_or(&"");
                return format!("Board: {name}");
            }
            BoardDown => "Next run",
            BoardUp => "Previous run",
            BoardLeft => "Column left / scroll time back",
            BoardRight => "Column right / scroll time forward",
            BoardOpen => "Into the board (from the sidebar) / open the selected run",
            BoardFilter => "Filter: all / per project / needs me",
            BoardLess => "Zoom out (timeline) / fewer worker slots (lanes)",
            BoardMore => "Zoom in (timeline) / more worker slots (lanes)",
            BoardNextView => "Next board view",
            BoardPrevView => "Previous board view",
            RunWorker(n) => return format!("Focus worker {n}"),
            RunAttach => "Attach to the focused worker (or orchestrator)",
            RunLog => "Focus the activity log (j/k scroll, esc leaves)",
            RunDiff => "Show the worktree diff",
            RunMessage => "Message the orchestrator",
            RunAnswer => {
                "Respond to what the run is waiting on (agent question, escalation, follow-up plan)"
            }
            RunQuestionPane => "Go to the pane of the agent that is asking",
            RunReviewer => "Attach to the reviewer (syna runs: open syna)",
            RunOrchestrator => "Attach to the orchestrator",
            RunOverride => "Override the selected finding",
            RunFullReview => "Ask for a full review now",
            RunOpenWorktree => "Open a shell in the worktree",
            RunPause => "Pause / resume the run",
            RunAbort => "Abort an active run, or archive a finished one",
            RunNextFinding => "Select next finding",
            RunPrevFinding => "Select previous finding",
            RunPrevWorker => "Focus the worker to the left; at the left edge, back to the sidebar",
            RunNextWorker => {
                "Focus the worker to the right; from the sidebar, into the page as it is"
            }
            RunArchive => "Archive a finished run (stops its orchestrator)",
            RunPlan => "Show the run's plan: tasks, workers, files and details",
            RunOptions | GateOptions => "Change run options (review, merge plan)",
            IntakeNext => "Next question",
            IntakePrev => "Previous question",
            IntakePick(n) => return format!("Pick option {}", (b'a' + n) as char),
            IntakeEdit => "Type a free-text answer",
            IntakeSubmit => "Submit answers",
            IntakeAssume => "Let it assume (logged in the PR body)",
            IntakeReject => "Reject the request",
            GateEdit => "Edit the PR (or merge commit) title and body",
            GateDiff => "Full diff",
            GateNote => "Add a note to the PR (or merge commit) body",
            GateApprove => "Approve (create the PR, or merge locally)",
            GateSendBack => "Send back to the workers with a note",
            GateDraft => "Open as draft PR",
            GateDiscard => "Discard the run",
            HubOpen => "Open the focused agent (its pane, or a subagent's transcript)",
            HubCard(n) => return format!("Focus card {n} (again: open it)"),
            HubNext => "Focus the next card",
            HubPrev => "Focus the previous card",
            HubLeft => "Focus the card to the left; at the left edge, back to the sidebar",
            HubRight => "Focus the card to the right; from the sidebar, into the page as it is",
            HubOrchestrator => "Open the orchestrator",
            HubCloseChild => "Close the focused child (its worktree stays)",
            HubLog => "Show the whole activity log (j/k scroll, esc leaves)",
            HubDiff => "Show the diff of the focused child's folder",
            HubArchive => "Archive / unarchive the hub",
            RefreshUsage => "Refresh usage now",
            SettingsEdit => "Edit the selected setting (toggles on/off, cycles choices)",
            SettingsReset => "Reset the selected setting to its default",
        };
        s.into()
    }

    /// Short label for screen footers.
    pub fn short(self) -> &'static str {
        use Action::*;
        match self {
            New => "new",
            Palette => "palette",
            NextWaiting => "next needing you",
            GotoBoard => "board",
            GotoUsage => "usage",
            GotoSettings => "settings",
            Back => "back",
            SidebarNarrower | SidebarWider => "sidebar width",
            Help => "help",
            Focus => "insert",
            NewPane => "pane",
            Review => "review",
            Switcher => "find",
            Quit => "detach",
            BoardView(_) => "views",
            BoardOpen => "open",
            BoardFilter => "filter",
            BoardLeft | BoardRight => "column/time",
            BoardLess | BoardMore => "zoom/slots",
            BoardNextView | BoardPrevView => "view",
            RunWorker(_) => "worker",
            RunAttach => "attach",
            RunLog => "log",
            RunDiff => "diff",
            RunMessage => "message",
            RunAnswer => "respond",
            RunQuestionPane => "go to pane",
            RunReviewer => "reviewer",
            RunOrchestrator => "orchestrator",
            RunOverride => "override",
            RunFullReview => "full review",
            RunOpenWorktree => "worktree",
            RunPause => "pause",
            RunAbort => "abort",
            RunNextFinding => "finding",
            RunPrevWorker | RunNextWorker => "worker",
            RunArchive => "archive",
            RunPlan => "plan",
            RunOptions | GateOptions => "options",
            IntakeNext => "next question",
            IntakePick(_) => "pick",
            IntakeEdit => "type answer",
            IntakeSubmit => "submit",
            IntakeAssume => "let it assume",
            IntakeReject => "reject",
            GateEdit => "edit PR",
            GateDiff => "diff",
            GateNote => "note",
            GateApprove => "approve & create PR",
            GateSendBack => "send back",
            GateDraft => "draft",
            GateDiscard => "discard",
            HubOpen => "open",
            HubCard(_) => "card",
            HubNext | HubPrev => "next card",
            HubLeft | HubRight => "card",
            HubOrchestrator => "orchestrator",
            HubCloseChild => "close child",
            HubLog => "log",
            HubDiff => "diff",
            HubArchive => "archive",
            RefreshUsage => "refresh",
            SettingsEdit => "edit",
            SettingsReset => "reset",
            _ => "",
        }
    }

    pub fn default_keys(self) -> Vec<String> {
        use Action::*;
        let k: &[&str] = match self {
            SelectNext => &["j", "down"],
            SelectPrev => &["k", "up"],
            NextProject => &["J"],
            PrevProject => &["K"],
            New => &["N"],
            Switcher => &["/"],
            Palette => &["ctrl-k", ":"],
            NextWaiting => &["n"],
            GotoProject(n) => return vec![format!("g {n}")],
            GotoBoard => &["g b"],
            GotoUsage => &["g u"],
            GotoSettings => &["g s"],
            Back => &["esc"],
            ToggleArchived => &["A"],
            ToggleCollapse => &["z a", "space"],
            CompactAll => &["C"],
            ToggleSidebar => &["b"],
            SidebarNarrower => &["<"],
            SidebarWider => &[">"],
            Help => &["?"],
            Quit => &["q"],
            QuitDaemon => &["Q"],
            Focus => &["enter", "i"],
            NewPane => &["t"],
            Pane(n) => return vec![n.to_string()],
            NextPane => &["]", "l", "tab"],
            PrevPane => &["[", "h", "backtab"],
            ClosePane => &["x"],
            Diff => &["d"],
            Review => &["R"],
            Archive => &["X"],
            RestartPane => &["r"],
            Compact => &["c"],
            ScrollUp => &["ctrl-u", "pgup"],
            ScrollDown => &["ctrl-d", "pgdn"],
            MakeHub => &["H"],
            BoardView(n) => return vec![n.to_string()],
            BoardDown => &["down"],
            BoardUp => &["up"],
            BoardLeft => &["left"],
            BoardRight => &["right"],
            BoardOpen => &["enter"],
            BoardFilter => &["f"],
            BoardLess => &["-"],
            BoardMore => &["+", "="],
            BoardNextView => &["]", "l", "tab"],
            BoardPrevView => &["[", "h", "backtab"],
            RunWorker(n) => return vec![n.to_string()],
            RunAttach => &["enter"],
            RunLog => &["L"],
            RunDiff => &["d"],
            RunMessage => &["m"],
            RunAnswer => &["a"],
            RunQuestionPane => &["w"],
            RunReviewer => &["r"],
            RunOrchestrator => &["O"],
            RunOverride => &["x"],
            RunFullReview => &["R"],
            RunOpenWorktree => &["o"],
            RunPause => &["p"],
            RunAbort => &["X"],
            RunNextFinding => &["tab"],
            RunPrevFinding => &["backtab"],
            RunPrevWorker => &["h", "left"],
            RunNextWorker => &["l", "right"],
            RunArchive => &[],
            RunPlan => &["P"],
            RunOptions | GateOptions => &["S"],
            IntakeNext => &["tab"],
            IntakePrev => &["backtab"],
            IntakePick(n) => return vec![((b'a' + n) as char).to_string()],
            IntakeEdit => &["enter", "i"],
            // Fallbacks for terminals that can't report alt-enter / shift-backspace
            // distinctly (no kitty keyboard protocol): ctrl-s, ctrl-a, alt-backspace.
            IntakeSubmit => &["alt-enter", "ctrl-s"],
            IntakeAssume => &["alt-shift-enter", "ctrl-a"],
            IntakeReject => &["shift-backspace", "alt-backspace"],
            GateEdit => &["e"],
            GateDiff => &["v"],
            GateNote => &["c"],
            GateApprove => &["alt-enter", "ctrl-s"],
            GateSendBack => &["s"],
            GateDraft => &["d"],
            GateDiscard => &["shift-backspace", "alt-backspace"],
            HubOpen => &["enter"],
            HubCard(n) => return vec![n.to_string()],
            HubNext => &["tab"],
            HubPrev => &["backtab"],
            HubLeft => &["h", "left"],
            HubRight => &["l", "right"],
            HubOrchestrator => &["O"],
            HubCloseChild => &["x"],
            HubLog => &["L"],
            HubDiff => &["d"],
            // Same key as Archive.
            HubArchive => &["X"],
            RefreshUsage => &["r"],
            SettingsEdit => &["enter", "e"],
            SettingsReset => &["x", "d"],
        };
        k.iter().map(|s| s.to_string()).collect()
    }
}

/// A single normalized key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeySpec {
    pub code: KeyCode,
    pub mods: KeyModifiers,
}

impl KeySpec {
    pub fn new(code: KeyCode, mods: KeyModifiers) -> Self {
        KeySpec { code, mods }.normalized()
    }

    pub fn from_event(ev: &KeyEvent) -> Self {
        Self::new(ev.code, ev.modifiers)
    }

    /// Canonical form: shift is folded into the character, ctrl-space has one spelling.
    fn normalized(mut self) -> Self {
        self.mods &= KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT;
        match self.code {
            KeyCode::Null => {
                self.code = KeyCode::Char(' ');
                self.mods |= KeyModifiers::CONTROL;
            }
            KeyCode::Char('@') if self.mods.contains(KeyModifiers::CONTROL) => {
                self.code = KeyCode::Char(' ');
            }
            KeyCode::Char(c) => {
                if self.mods.contains(KeyModifiers::SHIFT) && c.is_ascii_lowercase() {
                    self.code = KeyCode::Char(c.to_ascii_uppercase());
                }
                self.mods.remove(KeyModifiers::SHIFT);
            }
            KeyCode::BackTab => self.mods.remove(KeyModifiers::SHIFT),
            _ => {}
        }
        self
    }

    pub fn to_event(self) -> KeyEvent {
        KeyEvent::new(self.code, self.mods)
    }

    pub fn parse(s: &str) -> Option<KeySpec> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        let mut mods = KeyModifiers::NONE;
        let mut rest = s;
        loop {
            let lower = rest.to_ascii_lowercase();
            let prefix = [
                "ctrl-", "control-", "c-", "alt-", "meta-", "m-", "shift-", "s-",
            ]
            .into_iter()
            .find(|p| lower.starts_with(p) && rest.len() > p.len());
            let Some(p) = prefix else { break };
            mods |= match p {
                "ctrl-" | "control-" | "c-" => KeyModifiers::CONTROL,
                "alt-" | "meta-" | "m-" => KeyModifiers::ALT,
                _ => KeyModifiers::SHIFT,
            };
            rest = &rest[p.len()..];
        }
        let mut chars = rest.chars();
        let code = match (chars.next(), chars.next()) {
            (Some(c), None) => KeyCode::Char(c),
            _ => match rest.to_ascii_lowercase().as_str() {
                "space" | "spc" => KeyCode::Char(' '),
                "enter" | "return" | "cr" => KeyCode::Enter,
                "esc" | "escape" => KeyCode::Esc,
                "tab" => KeyCode::Tab,
                "backtab" => KeyCode::BackTab,
                "backspace" | "bs" => KeyCode::Backspace,
                "up" => KeyCode::Up,
                "down" => KeyCode::Down,
                "left" => KeyCode::Left,
                "right" => KeyCode::Right,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "pgup" | "pageup" => KeyCode::PageUp,
                "pgdn" | "pagedown" => KeyCode::PageDown,
                "del" | "delete" => KeyCode::Delete,
                "ins" | "insert" => KeyCode::Insert,
                f if f.starts_with('f') => {
                    KeyCode::F(f[1..].parse().ok().filter(|n| (1..=12).contains(n))?)
                }
                _ => return None,
            },
        };
        Some(KeySpec::new(code, mods))
    }
}

impl fmt::Display for KeySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.mods.contains(KeyModifiers::CONTROL) {
            write!(f, "C-")?;
        }
        if self.mods.contains(KeyModifiers::ALT) {
            write!(f, "M-")?;
        }
        if self.mods.contains(KeyModifiers::SHIFT) {
            write!(f, "S-")?;
        }
        match self.code {
            KeyCode::Char(' ') => write!(f, "Space"),
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::Enter => write!(f, "Enter"),
            KeyCode::Esc => write!(f, "Esc"),
            KeyCode::Tab => write!(f, "Tab"),
            KeyCode::BackTab => write!(f, "S-Tab"),
            KeyCode::Backspace => write!(f, "BS"),
            KeyCode::Up => write!(f, "↑"),
            KeyCode::Down => write!(f, "↓"),
            KeyCode::Left => write!(f, "←"),
            KeyCode::Right => write!(f, "→"),
            KeyCode::PageUp => write!(f, "PgUp"),
            KeyCode::PageDown => write!(f, "PgDn"),
            KeyCode::F(n) => write!(f, "F{n}"),
            other => write!(f, "{other:?}"),
        }
    }
}

pub type KeySeq = Vec<KeySpec>;

pub fn parse_seq(s: &str) -> Option<KeySeq> {
    let seq: Option<Vec<_>> = s.split_whitespace().map(KeySpec::parse).collect();
    seq.filter(|v| !v.is_empty())
}

pub fn seq_to_string(seq: &[KeySpec]) -> String {
    seq.iter()
        .map(|k| k.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

pub enum Lookup {
    Action(Action),
    /// The keys so far are a prefix of a longer binding.
    Pending,
    None,
}

pub struct Keymap {
    bindings: Vec<(KeySeq, Action)>,
}

impl Keymap {
    /// Defaults with `overrides` (action name -> comma-separated keys) applied.
    /// Returns the keymap and any warnings about invalid entries.
    pub fn new(overrides: &HashMap<String, String>) -> (Keymap, Vec<String>) {
        let mut warnings = vec![];
        let actions = Action::all();
        // Legacy names: `new_session` and `new_run` were merged into `new`.
        let mut overrides = overrides.clone();
        for legacy in LEGACY_NEW {
            if let Some(v) = overrides.remove(legacy) {
                overrides.entry("new".to_string()).or_insert(v);
            }
        }
        let overrides = &overrides;
        for name in overrides.keys() {
            if !actions.iter().any(|a| &a.name() == name) {
                warnings.push(format!("unknown action in [keys]: {name}"));
            }
        }
        let mut bindings = vec![];
        for a in actions {
            let keys: Vec<String> = match overrides.get(&a.name()) {
                Some(s) => s
                    .split(',')
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty())
                    .collect(),
                None => a.default_keys(),
            };
            for k in keys {
                match parse_seq(&k) {
                    Some(seq) => bindings.push((seq, a)),
                    None => warnings.push(format!("invalid key {k:?} for {}", a.name())),
                }
            }
        }
        // Overridden bindings take precedence over defaults bound to the same key.
        bindings.sort_by_key(|(_, a)| !overrides.contains_key(&a.name()));
        (Keymap { bindings }, warnings)
    }

    /// Look up `pending` + `key` for a screen context. `pending` is updated: cleared unless
    /// the result is Pending. Bindings of earlier contexts in `ctx.chain()` win.
    pub fn lookup(&self, pending: &mut KeySeq, key: KeySpec, ctx: Ctx) -> Lookup {
        pending.push(key);
        let chain = ctx.chain();
        let exact = chain.iter().find_map(|c| {
            self.bindings
                .iter()
                .find(|(s, a)| a.context() == *c && s == pending)
                .map(|(_, a)| *a)
        });
        if let Some(a) = exact {
            pending.clear();
            return Lookup::Action(a);
        }
        let longer = self.bindings.iter().any(|(s, a)| {
            chain.contains(&a.context()) && s.len() > pending.len() && s.starts_with(pending)
        });
        if longer {
            return Lookup::Pending;
        }
        let was_prefix = pending.len() > 1;
        pending.clear();
        if was_prefix {
            // Retry the key on its own (e.g. `z` then `j`).
            return self.lookup(pending, key, ctx);
        }
        Lookup::None
    }

    /// Actions of exactly this context that have at least one key, in `Action::all` order.
    pub fn actions_in(&self, ctx: Ctx) -> Vec<Action> {
        Action::all()
            .into_iter()
            .filter(|a| a.context() == ctx && !self.keys_for(*a).is_empty())
            .collect()
    }

    pub fn keys_for(&self, action: Action) -> Vec<String> {
        self.bindings
            .iter()
            .filter(|(_, a)| *a == action)
            .map(|(s, _)| seq_to_string(s))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> KeySpec {
        KeySpec::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn parse_leader_variants() {
        let cs = KeySpec::parse("ctrl-space").unwrap();
        assert_eq!(cs, KeySpec::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        // Terminals deliver ctrl-space either way.
        assert_eq!(cs, KeySpec::new(KeyCode::Null, KeyModifiers::NONE));
        assert_eq!(cs, KeySpec::new(KeyCode::Char('@'), KeyModifiers::CONTROL));
        assert_eq!(
            KeySpec::parse("ctrl-a").unwrap(),
            KeySpec::new(KeyCode::Char('a'), KeyModifiers::CONTROL)
        );
        assert_eq!(
            KeySpec::parse("C-b").unwrap(),
            KeySpec::new(KeyCode::Char('b'), KeyModifiers::CONTROL)
        );
        assert_eq!(KeySpec::parse("-").unwrap(), key('-'));
        assert_eq!(KeySpec::parse("f5").unwrap().code, KeyCode::F(5));
        assert!(KeySpec::parse("bogus").is_none());
    }

    #[test]
    fn shift_folds_into_char() {
        assert_eq!(
            KeySpec::new(KeyCode::Char('J'), KeyModifiers::SHIFT),
            key('J')
        );
        assert_eq!(
            KeySpec::new(KeyCode::Char('j'), KeyModifiers::SHIFT),
            key('J')
        );
        assert_eq!(KeySpec::parse("shift-j").unwrap(), key('J'));
    }

    #[test]
    fn default_lookup_and_sequences() {
        let (km, w) = Keymap::new(&HashMap::new());
        assert!(w.is_empty(), "{w:?}");
        let mut p = vec![];
        assert!(matches!(
            km.lookup(&mut p, key('j'), Ctx::Session),
            Lookup::Action(Action::SelectNext)
        ));
        assert!(matches!(
            km.lookup(&mut p, key('3'), Ctx::Session),
            Lookup::Action(Action::Pane(3))
        ));
        assert!(matches!(
            km.lookup(&mut p, key('z'), Ctx::Session),
            Lookup::Pending
        ));
        assert!(matches!(
            km.lookup(&mut p, key('a'), Ctx::Session),
            Lookup::Action(Action::ToggleCollapse)
        ));
        assert!(p.is_empty());
        // Broken sequence: the second key is retried alone.
        assert!(matches!(
            km.lookup(&mut p, key('z'), Ctx::Session),
            Lookup::Pending
        ));
        assert!(matches!(
            km.lookup(&mut p, key('k'), Ctx::Session),
            Lookup::Action(Action::SelectPrev)
        ));
        let ctrl_u = KeySpec::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(matches!(
            km.lookup(&mut p, ctrl_u, Ctx::Session),
            Lookup::Action(Action::ScrollUp)
        ));
        assert!(matches!(
            km.lookup(&mut p, key('Z'), Ctx::Session),
            Lookup::None
        ));
    }

    #[test]
    fn overrides_replace_defaults() {
        let mut o = HashMap::new();
        o.insert("new".to_string(), "M, ctrl-n".to_string());
        o.insert("nope".to_string(), "x".to_string());
        let (km, w) = Keymap::new(&o);
        assert_eq!(w.len(), 1);
        let mut p = vec![];
        assert!(matches!(
            km.lookup(&mut p, key('M'), Ctx::Session),
            Lookup::Action(Action::New)
        ));
        assert!(matches!(
            km.lookup(&mut p, key('N'), Ctx::Session),
            Lookup::None
        ));
        assert_eq!(km.keys_for(Action::New), vec!["M", "C-n"]);
    }

    #[test]
    fn legacy_new_names_alias_new() {
        for legacy in ["new_session", "new_run"] {
            let mut o = HashMap::new();
            o.insert(legacy.to_string(), "M".to_string());
            let (km, w) = Keymap::new(&o);
            assert!(w.is_empty(), "{w:?}");
            assert_eq!(km.keys_for(Action::New), vec!["M"]);
        }
        let (km, _) = Keymap::new(&HashMap::new());
        assert_eq!(km.keys_for(Action::New), vec!["N"]);
        let mut p = vec![];
        assert!(matches!(
            km.lookup(&mut p, key('S'), Ctx::Session),
            Lookup::None
        ));
    }

    #[test]
    fn contexts_shadow_global_keys() {
        let (km, w) = Keymap::new(&HashMap::new());
        assert!(w.is_empty(), "{w:?}");
        let mut p = vec![];
        let l = |km: &Keymap, p: &mut KeySeq, k: KeySpec, c: Ctx| match km.lookup(p, k, c) {
            Lookup::Action(a) => Some(a),
            _ => None,
        };
        assert_eq!(
            l(&km, &mut p, key('j'), Ctx::Board),
            Some(Action::SelectNext)
        );
        assert_eq!(
            l(
                &km,
                &mut p,
                KeySpec::new(KeyCode::Down, KeyModifiers::NONE),
                Ctx::Board
            ),
            Some(Action::BoardDown)
        );
        assert_eq!(l(&km, &mut p, key('j'), Ctx::Run), Some(Action::SelectNext));
        assert_eq!(
            l(&km, &mut p, key('3'), Ctx::Run),
            Some(Action::RunWorker(3))
        );
        assert_eq!(
            l(&km, &mut p, key('3'), Ctx::Board),
            Some(Action::BoardView(3))
        );
        assert_eq!(l(&km, &mut p, key('d'), Ctx::Gate), Some(Action::GateDraft));
        assert_eq!(l(&km, &mut p, key('d'), Ctx::Run), Some(Action::RunDiff));
        assert_eq!(l(&km, &mut p, key('P'), Ctx::Run), Some(Action::RunPlan));
        assert_eq!(l(&km, &mut p, key('P'), Ctx::Gate), Some(Action::RunPlan));
        assert_eq!(
            l(&km, &mut p, key('b'), Ctx::Intake),
            Some(Action::IntakePick(1))
        );
        assert_eq!(
            l(&km, &mut p, key('b'), Ctx::Run),
            Some(Action::ToggleSidebar)
        );
        // Intake and gate fall back to run actions they don't override.
        assert_eq!(l(&km, &mut p, key('X'), Ctx::Gate), Some(Action::RunAbort));
        assert_eq!(
            l(&km, &mut p, key('n'), Ctx::Gate),
            Some(Action::NextWaiting)
        );
        // X is the single archive/abort key.
        assert_eq!(
            l(&km, &mut p, key('X'), Ctx::Session),
            Some(Action::Archive)
        );
        assert_ne!(
            l(&km, &mut p, key('a'), Ctx::Session),
            Some(Action::Archive)
        );
        assert_ne!(l(&km, &mut p, key('Z'), Ctx::Run), Some(Action::RunArchive));
        // `g` is a prefix everywhere.
        assert!(matches!(
            km.lookup(&mut p, key('g'), Ctx::Run),
            Lookup::Pending
        ));
        assert_eq!(l(&km, &mut p, key('b'), Ctx::Run), Some(Action::GotoBoard));
        assert!(matches!(
            km.lookup(&mut p, key('g'), Ctx::Board),
            Lookup::Pending
        ));
        assert_eq!(
            l(&km, &mut p, key('2'), Ctx::Board),
            Some(Action::GotoProject(2))
        );
        // `g u` opens the usage view from anywhere; `r` refreshes there and restarts panes
        // in the pane view.
        assert!(matches!(
            km.lookup(&mut p, key('g'), Ctx::Session),
            Lookup::Pending
        ));
        assert_eq!(
            l(&km, &mut p, key('u'), Ctx::Session),
            Some(Action::GotoUsage)
        );
        assert!(matches!(
            km.lookup(&mut p, key('g'), Ctx::Usage),
            Lookup::Pending
        ));
        assert_eq!(
            l(&km, &mut p, key('u'), Ctx::Usage),
            Some(Action::GotoUsage)
        );
        assert_eq!(
            l(&km, &mut p, key('r'), Ctx::Usage),
            Some(Action::RefreshUsage)
        );
        assert_eq!(
            l(&km, &mut p, key('r'), Ctx::Session),
            Some(Action::RestartPane)
        );
        assert_eq!(
            l(&km, &mut p, key('j'), Ctx::Usage),
            Some(Action::SelectNext)
        );
        // `g s` opens the settings from anywhere; e/enter edit there, x/d reset.
        assert!(matches!(
            km.lookup(&mut p, key('g'), Ctx::Board),
            Lookup::Pending
        ));
        assert_eq!(
            l(&km, &mut p, key('s'), Ctx::Board),
            Some(Action::GotoSettings)
        );
        assert_eq!(
            l(&km, &mut p, key('e'), Ctx::Settings),
            Some(Action::SettingsEdit)
        );
        assert_eq!(
            l(
                &km,
                &mut p,
                KeySpec::new(KeyCode::Enter, KeyModifiers::NONE),
                Ctx::Settings
            ),
            Some(Action::SettingsEdit)
        );
        assert_eq!(
            l(&km, &mut p, key('x'), Ctx::Settings),
            Some(Action::SettingsReset)
        );
        assert_eq!(
            l(&km, &mut p, key('d'), Ctx::Settings),
            Some(Action::SettingsReset)
        );
        assert_eq!(
            l(&km, &mut p, key('k'), Ctx::Settings),
            Some(Action::SelectPrev)
        );
        // Modified enter / backspace.
        let alt_enter = KeySpec::new(KeyCode::Enter, KeyModifiers::ALT);
        let alt_shift_enter = KeySpec::new(KeyCode::Enter, KeyModifiers::ALT | KeyModifiers::SHIFT);
        let shift_bs = KeySpec::new(KeyCode::Backspace, KeyModifiers::SHIFT);
        let ctrl_s = KeySpec::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(
            l(&km, &mut p, alt_enter, Ctx::Intake),
            Some(Action::IntakeSubmit)
        );
        assert_eq!(
            l(&km, &mut p, alt_shift_enter, Ctx::Intake),
            Some(Action::IntakeAssume)
        );
        assert_eq!(
            l(&km, &mut p, shift_bs, Ctx::Intake),
            Some(Action::IntakeReject)
        );
        assert_eq!(
            l(&km, &mut p, alt_enter, Ctx::Gate),
            Some(Action::GateApprove)
        );
        assert_eq!(l(&km, &mut p, ctrl_s, Ctx::Gate), Some(Action::GateApprove));
        assert_eq!(
            l(&km, &mut p, shift_bs, Ctx::Gate),
            Some(Action::GateDiscard)
        );
        let plain_enter = KeySpec::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            l(&km, &mut p, plain_enter, Ctx::Intake),
            Some(Action::IntakeEdit)
        );
    }

    #[test]
    fn sidebar_width_keys() {
        let (km, w) = Keymap::new(&HashMap::new());
        assert!(w.is_empty(), "{w:?}");
        let mut p = vec![];
        for ctx in Ctx::ALL {
            assert!(
                matches!(
                    km.lookup(&mut p, key('<'), ctx),
                    Lookup::Action(Action::SidebarNarrower)
                ),
                "{ctx:?}"
            );
            assert!(
                matches!(
                    km.lookup(&mut p, key('>'), ctx),
                    Lookup::Action(Action::SidebarWider)
                ),
                "{ctx:?}"
            );
        }
        let mut o = HashMap::new();
        o.insert("sidebar_wider".to_string(), "+".to_string());
        let (km, w) = Keymap::new(&o);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(km.keys_for(Action::SidebarWider), vec!["+"]);
        assert_eq!(Action::SidebarNarrower.name(), "sidebar_narrower");
    }

    #[test]
    fn names_are_unique() {
        let names: Vec<String> = Action::all().into_iter().map(Action::name).collect();
        let set: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(set.len(), names.len());
    }
}
