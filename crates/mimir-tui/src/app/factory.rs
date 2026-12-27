//! Build-factory screens of the app: board navigation, run / intake / gate actions, their
//! modals, the palette and focus handling. Pure like the rest of `App`.

use super::{App, Confirm, ConfirmAction, Modal, Mode, RunOption, Screen, Sel};
use crate::factory::{
    AnswerMode, AskKind, Blocker, EscalationAction, GateAction, PrDraft, Run, Target,
};
use crate::keymap::{Action, Ctx};
use crate::model::{Id, RecentRef, now_secs};
use crate::palette::{Palette, PaletteRun};
use crate::protocol::{ClientMsg, NewPane, ReviewTool};
use crate::runs::{self, RunScreen};
use crate::ui::common::base_label;
use crate::widgets::{Picker, PickerOutcome, TextArea, TextInput};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashMap;

/// Timeline window widths (seconds) for `-` / `+`.
pub const TIMELINE_ZOOMS: [u64; 6] = [3600, 2 * 3600, 4 * 3600, 8 * 3600, 12 * 3600, 24 * 3600];

/// Run screen state (for one run; reset when another run is shown).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunUi {
    pub run_id: Id,
    /// Focused worker (index into `Run::workers`).
    pub worker: Option<usize>,
    /// Selected finding (index into `runs::shown_findings`).
    pub finding: usize,
    /// The activity log has focus (j/k scroll it).
    pub log_focus: bool,
    /// Lines scrolled up from the newest log entry.
    pub log_scroll: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AnswerSel {
    /// One of the question's options.
    Option(usize),
    Text(String),
}

/// Intake screen state (for one run).
#[derive(Clone, Debug, Default)]
pub struct IntakeUi {
    pub run_id: Id,
    /// Index into the open questions.
    pub question: usize,
    pub answers: HashMap<Id, AnswerSel>,
    /// Free-text answer being typed for the current question.
    pub editing: Option<TextInput>,
}

#[derive(Clone, Debug)]
pub struct BoardUi {
    /// Row within the current view (or column, for kanban).
    pub cursor: usize,
    /// Kanban column.
    pub col: usize,
    /// Timeline zoom (index into `TIMELINE_ZOOMS`).
    pub zoom: usize,
    /// Timeline: seconds scrolled back from now.
    pub offset: u64,
    /// Where keys go on the board: the sidebar or inside the view.
    pub focus: BoardFocus,
    /// A run was opened from inside the board; going back returns there.
    pub resume: bool,
}

/// Board focus, like a session: from the sidebar h/l switch views (as they switch pane
/// tabs) and enter goes into the view; esc or the leader comes back out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BoardFocus {
    /// j/k move the sidebar; h/l switch views; enter goes into the view.
    #[default]
    Sidebar,
    /// hjkl move inside the view; enter opens the selected run; 1-4 still switch views.
    Content,
}

impl Default for BoardUi {
    fn default() -> Self {
        BoardUi {
            cursor: 0,
            col: 0,
            zoom: 3,
            offset: 0,
            focus: BoardFocus::Sidebar,
            resume: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteKind {
    /// Gate: back to the workers with this note.
    SendBack,
    /// Gate: append a note to the PR body.
    PrNote,
}

/// Submit in modals and text fields: alt-enter, ctrl-enter or ctrl-s.
pub fn is_submit(ev: &KeyEvent) -> bool {
    let m = ev.modifiers;
    (ev.code == KeyCode::Enter && m.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL))
        || (ev.code == KeyCode::Char('s') && m.contains(KeyModifiers::CONTROL))
}

impl App {
    // ---- queries ----

    /// The base branch a new run in this project lands on, resolved like the daemon's
    /// `compute_base`: `[factory] pr_base` (per project, then global), else the repo's default.
    pub fn base_branch(&self, project_name: &str, repo: &std::path::Path) -> String {
        self.pr_base_overrides
            .get(project_name)
            .or(self.pr_base.as_ref())
            .map(|b| b.trim())
            .filter(|b| !b.is_empty())
            .map(String::from)
            .unwrap_or_else(|| crate::git::default_branch(repo))
    }

    /// Worker slots in effect (the daemon's runtime value, else the config default).
    pub fn worker_slots(&self) -> usize {
        if self.state.worker_slots == 0 {
            self.default_slots as usize
        } else {
            self.state.worker_slots as usize
        }
    }

    /// The PR draft shown at the gate: the local edit if any, else the run's.
    pub fn pr_draft(&self, r: &Run) -> PrDraft {
        self.gate_drafts
            .get(&r.id)
            .cloned()
            .unwrap_or_else(|| r.pr_draft.clone())
    }

    /// Run screen state of the selected run (defaults if none yet).
    pub fn run_ui_for(&self, run_id: &str) -> RunUi {
        match &self.run_ui {
            Some(u) if u.run_id == run_id => u.clone(),
            _ => RunUi {
                run_id: run_id.to_string(),
                ..RunUi::default()
            },
        }
    }

    fn run_ui_mut(&mut self) -> Option<&mut RunUi> {
        let id = self.selected_run()?.id.clone();
        if self.run_ui.as_ref().is_none_or(|u| u.run_id != id) {
            self.run_ui = Some(RunUi {
                run_id: id,
                ..RunUi::default()
            });
        }
        self.run_ui.as_mut()
    }

    fn intake_mut(&mut self) -> Option<&mut IntakeUi> {
        let id = self.selected_run()?.id.clone();
        if self.intake_ui.as_ref().is_none_or(|u| u.run_id != id) {
            self.intake_ui = Some(IntakeUi {
                run_id: id,
                ..IntakeUi::default()
            });
        }
        self.intake_ui.as_mut()
    }

    /// Intake state for drawing (None if it belongs to another run).
    pub fn intake_for(&self, run_id: &str) -> Option<&IntakeUi> {
        self.intake_ui.as_ref().filter(|u| u.run_id == run_id)
    }

    /// Number of selectable rows in the current board view (for kanban: in the column).
    fn board_len(&self) -> usize {
        match self.factory.view {
            1 => runs::kanban(&self.state)
                .get(self.board.col)
                .map_or(0, Vec::len),
            3 => runs::timeline_runs(&self.state, now_secs()).len(),
            4 => runs::lanes(&self.state, self.worker_slots()).len(),
            _ => {
                let (inbox, rows) = runs::pipeline_items(&self.state, self.show_archived);
                inbox.len() + rows.len()
            }
        }
    }

    /// The run under the board cursor.
    pub fn board_selected_run(&self) -> Option<Id> {
        let c = self.board.cursor;
        match self.factory.view {
            1 => runs::kanban(&self.state)
                .get(self.board.col)?
                .get(c)
                .map(|r| r.id.clone()),
            3 => runs::timeline_runs(&self.state, now_secs())
                .get(c)
                .map(|r| r.id.clone()),
            4 => {
                let lane = runs::lanes(&self.state, self.worker_slots())
                    .into_iter()
                    .nth(c)?;
                lane.now.or(lane.next).map(|(id, _)| id)
            }
            _ => {
                let (inbox, rows) = runs::pipeline_items(&self.state, self.show_archived);
                inbox.iter().chain(rows.iter()).nth(c).map(|r| r.id.clone())
            }
        }
    }

    // ---- navigation ----

    pub(super) fn open_board(&mut self) {
        if self.state.runs.is_empty() {
            return self.notice("No runs yet. Press N for a new request.");
        }
        self.set_sel(Sel::Board);
    }

    pub(super) fn back(&mut self) {
        // First out of the page, back to the sidebar.
        if self.page_focused() {
            self.page_focus = None;
            return;
        }
        match self.screen() {
            Screen::Pane if self.run_pane.is_some() => {
                self.run_pane = None;
                self.mode = Mode::Normal;
                self.after_select();
            }
            Screen::Settings => self.leave_settings(),
            Screen::Run | Screen::Intake | Screen::Gate => {
                let resume = std::mem::take(&mut self.board.resume);
                self.open_board();
                if resume && self.sel == Some(Sel::Board) {
                    self.board.focus = BoardFocus::Content;
                }
            }
            _ => {}
        }
    }

    pub(super) fn apply_pending_run(&mut self) {
        let Some(id) = self.pending_run.clone() else {
            return;
        };
        if self.state.run(&id).is_some() {
            self.pending_run = None;
            self.modal = None;
            self.touch_recent(RecentRef::Run(id.clone()));
            self.set_sel(Sel::Run(id));
        }
    }

    /// Show this run, session or pane (or run short id) once state is known.
    pub fn set_focus_target(&mut self, id: String) {
        self.pending_target = Some(id);
        if self.have_state {
            self.apply_pending_target();
        }
    }

    pub(super) fn apply_pending_target(&mut self) {
        if !self.have_state {
            return;
        }
        let Some(id) = self.pending_target.take() else {
            return;
        };
        let run = self
            .state
            .runs
            .iter()
            .find(|r| r.id == id || r.short_id() == id)
            .map(|r| r.id.clone());
        if let Some(rid) = run {
            return self.set_sel(Sel::Run(rid));
        }
        let owning_run = |sid: &str| {
            let s = self.state.session(sid)?;
            s.run_id.clone().filter(|r| self.state.run(r).is_some())
        };
        if self.state.session(&id).is_some() {
            match owning_run(&id) {
                Some(rid) => self.set_sel(Sel::Run(rid)),
                None => self.select_session(&id),
            }
            return;
        }
        let pane_session = self.state.sessions.iter().find_map(|s| {
            s.panes
                .iter()
                .position(|p| p.id == id)
                .map(|i| (s.id.clone(), i))
        });
        match pane_session {
            Some((sid, idx)) => match owning_run(&sid) {
                Some(rid) => {
                    self.set_sel(Sel::Run(rid));
                    self.run_pane = Some(id);
                    self.after_select();
                }
                None => {
                    self.selected_pane.insert(sid.clone(), idx);
                    self.select_session(&sid);
                    if self.selected_hub().is_some() {
                        self.run_pane = Some(id);
                        self.after_select();
                    }
                }
            },
            None => self.error(format!("--focus: no run, session or pane {id}")),
        }
    }

    /// Attach to a pane of the run's session matching `matches`, or ask the daemon to add
    /// `new` there (shown once it appears). Returns true when a pane was requested.
    fn open_run_pane(
        &mut self,
        matches: impl Fn(&crate::model::Pane) -> bool,
        new: NewPane,
        label: &str,
    ) -> bool {
        let Some(s) = self.run_session() else {
            self.notice("Run has no worktree yet");
            return false;
        };
        if let Some(id) = s.panes.iter().find(|p| matches(p)).map(|p| p.id.clone()) {
            self.attach_run_pane(Some(id), label);
            return false;
        }
        let session_id = s.id.clone();
        self.pending_pane = Some(super::PendingPane {
            session_id: session_id.clone(),
            known: s.panes.iter().map(|p| p.id.clone()).collect(),
            input: None,
            for_run: true,
        });
        self.send(ClientMsg::AddPane {
            session_id,
            pane: new,
        });
        true
    }

    /// Attach to one of the selected run's (or hub's) panes (pane view; esc returns).
    pub(super) fn attach_run_pane(&mut self, pane_id: Option<Id>, label: &str) {
        let Some(pane_id) = pane_id else {
            return self.notice(format!("No {label} pane"));
        };
        let running = self
            .run_session()
            .or_else(|| self.selected_hub())
            .is_some_and(|s| s.panes.iter().any(|p| p.id == pane_id));
        if !running {
            return self.notice(format!("{label} is not running"));
        }
        self.run_pane = Some(pane_id);
        self.mode = Mode::Normal;
        self.after_select();
        let k = |a: Action| self.keymap.keys_for(a).first().cloned().unwrap_or_default();
        let typing = if self.watch_only() {
            "watch only".to_string()
        } else {
            format!("{} to type", k(Action::Focus))
        };
        let home = if self.selected_run().is_some() {
            "run"
        } else {
            "hub"
        };
        self.notice(format!(
            "{label}: {typing}, {} back to the {home}",
            k(Action::Back)
        ));
    }

    fn confirm_archive_run(&mut self, r: &Run) {
        self.modal = Some(Modal::Confirm(Confirm {
            prompt: format!(
                "Archive {} \"{}\"? Stops its orchestrator; the worktree stays. [y/N]",
                r.short_id(),
                r.title
            ),
            yes: ConfirmAction::ArchiveRun(r.id.clone()),
            no: None,
            default_yes: false,
        }));
    }

    fn show_diff(&mut self, r_title: String) {
        // No worktree (an in-place run, or none yet): the run's own project folder.
        let run_project = self
            .selected_run()
            .and_then(|r| self.state.project(&r.project_id))
            .map(|p| p.path.clone());
        let dir = self
            .run_session()
            .and_then(|s| s.worktree.as_ref().map(|w| w.path.clone()))
            .or(run_project)
            .or_else(|| self.selected_project().map(|p| p.path.clone()));
        let Some(dir) = dir else {
            return self.notice("No worktree for this run yet");
        };
        self.show_diff_in(&dir, r_title);
    }

    /// The uncommitted and branch diff of `dir` in a scrollable modal.
    pub(super) fn show_diff_in(&mut self, dir: &std::path::Path, title: String) {
        match crate::git::worktree_diff(dir, self.pr_base.as_deref()) {
            Ok(text) => {
                let lines = text.lines().map(String::from).collect();
                self.modal = Some(Modal::Text {
                    title: format!("Diff · {title}"),
                    lines,
                    scroll: 0,
                });
            }
            Err(e) => self.error(e),
        }
    }

    // ---- keys handled by the screen before the keymap ----

    /// Translate an action on the board for the current focus level. Returns `None` when
    /// the key was consumed here (a focus change, or a key that does nothing at this level).
    pub(super) fn board_focus_action(&mut self, a: Action) -> Option<Action> {
        use Action::*;
        use BoardFocus::*;
        let to = |app: &mut App, f: BoardFocus| {
            app.board.focus = f;
            None
        };
        match (self.board.focus, a) {
            // Enter goes into the view, esc comes back out.
            (Sidebar, BoardOpen | Focus) => to(self, Content),
            (Content, Focus) => Some(BoardOpen),
            (Content, Back) => to(self, Sidebar),
            // From the sidebar, arrows act like hjkl: up/down move the sidebar, left/right
            // switch views.
            (Sidebar, BoardDown) => Some(SelectNext),
            (Sidebar, BoardUp) => Some(SelectPrev),
            (Sidebar, BoardRight) => Some(BoardNextView),
            (Sidebar, BoardLeft) => Some(BoardPrevView),
            // Inside the view hjkl navigate it.
            (Content, SelectNext) => Some(BoardDown),
            (Content, SelectPrev) => Some(BoardUp),
            (Content, BoardNextView) => Some(BoardRight),
            (Content, BoardPrevView) => Some(BoardLeft),
            _ => Some(a),
        }
    }

    /// Free-text answers at intake and the focused activity log take raw keys.
    pub(super) fn screen_key(&mut self, ev: &KeyEvent) -> bool {
        match self.screen() {
            Screen::Intake => self.intake_edit_key(ev),
            Screen::Run => self.log_key(ev),
            Screen::Hub => self.hub_log_key(ev),
            Screen::Settings => self.settings_edit_key(ev),
            _ => false,
        }
    }

    fn intake_edit_key(&mut self, ev: &KeyEvent) -> bool {
        let Some(r) = self.selected_run() else {
            return false;
        };
        let qs: Vec<Id> = runs::open_questions(r)
            .iter()
            .map(|q| q.id.clone())
            .collect();
        let Some(ui) = self.intake_mut() else {
            return false;
        };
        let Some(mut ed) = ui.editing.take() else {
            return false;
        };
        let qid = qs.get(ui.question).cloned();
        let commit = |ui: &mut IntakeUi, ed: &TextInput| {
            let Some(qid) = &qid else { return };
            let text = ed.value().trim().to_string();
            if !text.is_empty() {
                ui.answers.insert(qid.clone(), AnswerSel::Text(text));
            } else if matches!(ui.answers.get(qid), Some(AnswerSel::Text(_))) {
                ui.answers.remove(qid);
            }
        };
        if is_submit(ev) {
            commit(ui, &ed);
            self.factory_action(Action::IntakeSubmit);
            return true;
        }
        match ev.code {
            KeyCode::Enter => commit(ui, &ed),
            KeyCode::Esc => {}
            KeyCode::Tab => {
                commit(ui, &ed);
                if !qs.is_empty() {
                    ui.question = (ui.question + 1) % qs.len();
                }
            }
            _ => {
                ed.handle_key(ev);
                ui.editing = Some(ed);
            }
        }
        true
    }

    fn log_key(&mut self, ev: &KeyEvent) -> bool {
        let Some(r) = self.selected_run() else {
            return false;
        };
        let n = r.log.len();
        let Some(ui) = self.run_ui_mut().filter(|u| u.log_focus) else {
            return false;
        };
        if ev.code == KeyCode::Esc {
            ui.log_focus = false;
            return true;
        }
        scroll_up_key(ev, &mut ui.log_scroll, n)
    }

    // ---- actions ----

    pub(super) fn factory_action(&mut self, a: Action) {
        if a.context() == Ctx::Board {
            return self.board_action(a);
        }
        let Some(r) = self.selected_run().cloned() else {
            return self.notice("No run selected");
        };
        let run_id = r.id.clone();
        match a {
            Action::RunWorker(n) => {
                let idx = n as usize - 1;
                let Some(w) = r.workers.get(idx) else {
                    return self.notice(format!("No worker {n}"));
                };
                let (pane, name) = (w.pane_id.clone(), w.name.clone());
                self.focus_page();
                let ui = self.run_ui_mut().expect("run selected");
                if ui.worker == Some(idx) {
                    self.attach_run_pane(Some(pane), &name);
                } else {
                    ui.worker = Some(idx);
                }
            }
            Action::RunAttach => {
                let ui = self.run_ui_for(&run_id);
                match ui.worker.and_then(|i| r.workers.get(i)) {
                    Some(w) => self.attach_run_pane(Some(w.pane_id.clone()), &w.name.clone()),
                    None => self.attach_run_pane(r.orchestrator_pane.clone(), "orchestrator"),
                }
            }
            Action::RunOrchestrator => {
                self.attach_run_pane(r.orchestrator_pane.clone(), "orchestrator")
            }
            Action::RunReviewer => {
                if r.reviewer_pane.is_none() && r.reviewer == crate::factory::RunReviewer::Syna {
                    let info = match (&r.syna.review_id, r.syna.iteration) {
                        (None, _) => "syna review not submitted yet".to_string(),
                        (Some(id), Some(n)) => {
                            format!("syna review {id} (iteration {n}): {}", r.syna.status)
                        }
                        (Some(id), None) => format!("syna review {id}: {}", r.syna.status),
                    };
                    let info = match &r.syna.error {
                        Some(e) => format!("{info}: {e}"),
                        None => info,
                    };
                    let sent = self.open_run_pane(
                        |p| p.kind == crate::model::PaneKind::Shell && p.title == "syna",
                        NewPane::Review(ReviewTool::Syna),
                        "syna",
                    );
                    if sent {
                        self.notice(info);
                    }
                } else {
                    self.attach_run_pane(r.reviewer_pane.clone(), "reviewer")
                }
            }
            Action::RunLog => {
                let ui = self.run_ui_mut().expect("run selected");
                ui.log_focus = !ui.log_focus;
            }
            Action::RunDiff | Action::GateDiff => {
                self.show_diff(format!("{} {}", r.short_id(), r.title))
            }
            Action::RunMessage => {
                // Workers are never written to, whichever is focused.
                let target = r
                    .orchestrator_pane
                    .clone()
                    .map(|p| (p, "orchestrator".to_string()))
                    .or_else(|| r.reviewer_pane.clone().map(|p| (p, "reviewer".to_string())));
                match target {
                    Some((pane_id, target)) => {
                        self.modal = Some(Modal::Message {
                            run_id,
                            pane_id,
                            target,
                            input: TextArea::default(),
                        })
                    }
                    None => self.notice("No agent to message yet"),
                }
            }
            Action::RunAnswer => {
                let mut items = pending_items(&r, self.run_ui_for(&run_id).worker);
                match items.len() {
                    0 => self.notice("Nothing is waiting for an answer"),
                    1 => self.open_pending(&r, run_id, items.remove(0).1),
                    _ => {
                        self.modal = Some(Modal::Respond {
                            run_id,
                            picker: Picker::new("Waiting on you", items),
                        })
                    }
                }
            }
            Action::RunQuestionPane => {
                match runs::shown_question(&r, self.run_ui_for(&run_id).worker) {
                    None => self.notice("No agent is asking anything"),
                    Some(q) => {
                        let (pane, name) = (q.pane_id.clone(), r.agent_name(&q.pane_id));
                        self.attach_run_pane(Some(pane), &name)
                    }
                }
            }
            Action::RunOverride => {
                let ui = self.run_ui_for(&run_id);
                let shown = runs::shown_findings(&r);
                match shown.get(ui.finding) {
                    None => self.notice("No finding selected"),
                    Some(f) if f.overridden => self.notice("Already overridden"),
                    Some(f) if f.muted => self.notice("Muted: level not in act_on"),
                    Some(f) => {
                        let finding_id = f.id.clone();
                        self.send(ClientMsg::OverrideFinding { run_id, finding_id });
                        self.notice("Finding overridden");
                    }
                }
            }
            Action::RunNextWorker | Action::RunPrevWorker => {
                // Intake and gate inherit the run keys but have no worker cards.
                if self.screen() != Screen::Run {
                    return;
                }
                // The run page draws at most nine workers.
                let n = r.workers.len().min(9);
                if a == Action::RunNextWorker {
                    // From the sidebar it only enters the page: no worker gets selected,
                    // and a selected one stays.
                    if !self.page_focused() {
                        self.focus_page();
                    } else if n > 0 {
                        let ui = self.run_ui_mut().expect("run selected");
                        ui.worker = Some(match ui.worker.filter(|&i| i < n) {
                            None => 0,
                            Some(i) => (i + 1).min(n - 1),
                        });
                    }
                    return;
                }
                // Left never enters the page: the sidebar is already the leftmost place.
                if !self.page_focused() || self.run_ui_for(&run_id).log_focus {
                    return;
                }
                let ui = self.run_ui_mut().expect("run selected");
                let was = ui.worker.filter(|_| n > 0);
                if n > 0 {
                    ui.worker = was.and_then(|i| i.checked_sub(1));
                }
                // From the first worker (or none) it goes back to the sidebar.
                if was.is_none_or(|i| i == 0) {
                    self.page_focus = None;
                }
            }
            Action::RunNextFinding | Action::RunPrevFinding => {
                self.focus_page();
                let n = r.findings.len();
                if n == 0 {
                    return;
                }
                let ui = self.run_ui_mut().expect("run selected");
                ui.finding = if a == Action::RunNextFinding {
                    (ui.finding + 1) % n
                } else {
                    (ui.finding + n - 1) % n
                };
            }
            Action::RunFullReview => {
                self.send(ClientMsg::FullReview { run_id });
                self.notice("Full review requested");
            }
            Action::RunOpenWorktree => {
                self.open_run_pane(
                    |p| p.kind == crate::model::PaneKind::Shell && p.title != "syna",
                    NewPane::Shell,
                    "worktree shell",
                );
            }
            Action::RunPause => {
                if r.paused {
                    self.send(ClientMsg::ResumeRun { run_id });
                } else {
                    self.send(ClientMsg::PauseRun { run_id });
                }
            }
            Action::RunAbort if r.stage.is_finished() => {
                if r.archived {
                    self.notice("This run has already finished");
                } else {
                    self.confirm_archive_run(&r);
                }
            }
            Action::RunAbort => {
                self.modal = Some(Modal::Confirm(Confirm {
                    prompt: format!(
                        "Abort {} \"{}\"? Agents are stopped. [y/N]",
                        r.short_id(),
                        r.title
                    ),
                    yes: ConfirmAction::AbortRun(run_id),
                    no: None,
                    default_yes: false,
                }))
            }
            Action::RunOptions | Action::GateOptions => {
                let picker = run_options_picker(&r);
                self.modal = Some(Modal::RunOptions { run_id, picker });
            }
            Action::RunPlan => {
                if r.tasks.is_empty() && r.pending_plan.is_none() {
                    self.notice("No plan yet");
                } else {
                    self.modal = Some(Modal::Plan { run_id, scroll: 0 });
                }
            }
            Action::RunArchive => {
                if r.stage.is_finished() && !r.archived {
                    self.confirm_archive_run(&r);
                } else {
                    self.notice("Only a finished run can be archived");
                }
            }
            Action::IntakeNext | Action::IntakePrev => {
                let n = runs::open_questions(&r).len();
                if n == 0 {
                    return;
                }
                let ui = self.intake_mut().expect("run selected");
                ui.question = if a == Action::IntakeNext {
                    (ui.question + 1) % n
                } else {
                    (ui.question + n - 1) % n
                };
            }
            Action::IntakePick(i) => {
                let qs = runs::open_questions(&r);
                let n = qs.len();
                let ui = self.intake_mut().expect("run selected");
                let Some(q) = qs.get(ui.question.min(n.saturating_sub(1))) else {
                    return;
                };
                if (i as usize) < q.options.len() {
                    ui.answers
                        .insert(q.id.clone(), AnswerSel::Option(i as usize));
                    if ui.question + 1 < n {
                        ui.question += 1;
                    }
                } else {
                    self.notice(format!("No option {}", (b'a' + i) as char));
                }
            }
            Action::IntakeEdit => {
                let qs = runs::open_questions(&r);
                let ui = self.intake_mut().expect("run selected");
                let Some(q) = qs.get(ui.question) else { return };
                let cur = match ui.answers.get(&q.id) {
                    Some(AnswerSel::Text(t)) => t.clone(),
                    _ => String::new(),
                };
                ui.editing = Some(TextInput::new(&cur));
            }
            Action::IntakeSubmit | Action::IntakeAssume => {
                let ui = self.intake_mut().expect("run selected").clone();
                let mut answers = vec![];
                let mut missing = vec![];
                for (i, q) in runs::open_questions(&r).iter().enumerate() {
                    match ui.answers.get(&q.id) {
                        Some(AnswerSel::Option(k)) => {
                            answers.push((q.id.clone(), q.options[*k].clone()))
                        }
                        Some(AnswerSel::Text(t)) => answers.push((q.id.clone(), t.clone())),
                        None => missing.push(i + 1),
                    }
                }
                let mode = if a == Action::IntakeSubmit {
                    AnswerMode::Answer
                } else {
                    AnswerMode::Assume
                };
                if mode == AnswerMode::Answer && !missing.is_empty() {
                    let k = self.keymap.keys_for(Action::IntakeAssume).join("/");
                    let list = missing
                        .iter()
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    return self.error(format!(
                        "Answer question {list} first, or let it assume ({k})"
                    ));
                }
                self.intake_ui = None;
                self.send(ClientMsg::AnswerIntake {
                    run_id,
                    answers,
                    mode,
                });
                self.notice(if mode == AnswerMode::Answer {
                    "Answers sent"
                } else {
                    "Letting it assume"
                });
            }
            Action::IntakeReject => {
                self.modal = Some(Modal::Confirm(Confirm {
                    prompt: format!(
                        "Reject {} \"{}\"? The run is discarded. [y/N]",
                        r.short_id(),
                        r.title
                    ),
                    yes: ConfirmAction::RejectIntake(run_id),
                    no: None,
                    default_yes: false,
                }))
            }
            Action::GateEdit => {
                let d = self.pr_draft(&r);
                self.modal = Some(Modal::EditPr {
                    run_id,
                    title: TextInput::new(&d.title),
                    body: TextArea::new(&d.body),
                    body_focus: false,
                });
            }
            Action::GateNote | Action::GateSendBack => {
                let kind = if a == Action::GateNote {
                    NoteKind::PrNote
                } else {
                    NoteKind::SendBack
                };
                self.modal = Some(Modal::Note {
                    run_id,
                    kind,
                    input: TextArea::default(),
                });
            }
            Action::GateDraft if r.target == Target::LocalMerge => {
                self.notice("Draft does not apply to a local merge");
            }
            Action::GateApprove | Action::GateDraft => {
                let local = r.target == Target::LocalMerge;
                let d = self.pr_draft(&r);
                if d.title.trim().is_empty() {
                    let what = match (r.in_place, local) {
                        (true, _) => "commit",
                        (false, true) => "merge commit",
                        (false, false) => "PR",
                    };
                    return self.error(format!("The {what} needs a title (e to edit)"));
                }
                self.gate_drafts.remove(&run_id);
                let (title, body) = (d.title, d.body);
                let (action, msg) = if a == Action::GateApprove {
                    let msg = match (r.in_place, local) {
                        (true, _) => format!("Committing on {}", base_label(&r)),
                        (false, true) => format!("Merging into {}", base_label(&r)),
                        (false, false) => "Creating the PR".into(),
                    };
                    (GateAction::Approve { title, body }, msg)
                } else {
                    (
                        GateAction::Draft { title, body },
                        "Creating a draft PR".into(),
                    )
                };
                self.send(ClientMsg::Gate { run_id, action });
                self.notice(msg);
            }
            Action::GateDiscard => {
                self.modal = Some(Modal::Confirm(Confirm {
                    prompt: if r.in_place {
                        format!("Discard {} \"{}\"? [y/N]", r.short_id(), r.title)
                    } else {
                        format!(
                            "Discard {} \"{}\"? The worktree is archived. [y/N]",
                            r.short_id(),
                            r.title
                        )
                    },
                    yes: ConfirmAction::DiscardRun(run_id),
                    no: None,
                    default_yes: false,
                }))
            }
            _ => {}
        }
    }

    fn board_action(&mut self, a: Action) {
        let reset = |app: &mut App| {
            app.board.cursor = 0;
            app.mark_ui_dirty();
        };
        match a {
            Action::BoardView(n) => {
                self.factory.view = n;
                reset(self);
                if self.screen() != Screen::Board {
                    self.open_board();
                }
            }
            Action::BoardNextView | Action::BoardPrevView => {
                // Cycle 1..=4 like panes (view 0 = the default, pipeline).
                let cur = if self.factory.view == 0 {
                    2
                } else {
                    self.factory.view
                };
                let n = crate::ui::board::VIEW_NAMES.len() as u8;
                self.factory.view = if a == Action::BoardNextView {
                    cur % n + 1
                } else {
                    (cur + n - 2) % n + 1
                };
                reset(self);
            }
            Action::BoardDown | Action::BoardUp => {
                let n = self.board_len();
                if n == 0 {
                    return;
                }
                let c = self.board.cursor.min(n - 1);
                self.board.cursor = if a == Action::BoardDown {
                    (c + 1).min(n - 1)
                } else {
                    c.saturating_sub(1)
                };
            }
            Action::BoardLeft | Action::BoardRight => match self.factory.view {
                1 => {
                    let cols = crate::factory::Stage::BOARD.len();
                    self.board.col = if a == Action::BoardRight {
                        (self.board.col + 1).min(cols - 1)
                    } else {
                        self.board.col.saturating_sub(1)
                    };
                    self.board.cursor = self.board.cursor.min(self.board_len().saturating_sub(1));
                }
                3 => {
                    let step = TIMELINE_ZOOMS[self.board.zoom] / 4;
                    self.board.offset = if a == Action::BoardLeft {
                        (self.board.offset + step).min(7 * 86400)
                    } else {
                        self.board.offset.saturating_sub(step)
                    };
                }
                _ => {}
            },
            Action::BoardOpen => match self.board_selected_run() {
                Some(id) => {
                    self.set_sel(Sel::Run(id));
                    self.board.resume = true;
                }
                None => self.notice("Nothing selected"),
            },
            Action::BoardFilter => {
                match runs::next_filter(&self.state) {
                    runs::Filter::All => {
                        self.factory.project_filter = None;
                        self.factory.needs_me_only = false;
                    }
                    runs::Filter::Project(p) => {
                        self.factory.project_filter = Some(p);
                        self.factory.needs_me_only = false;
                    }
                    runs::Filter::NeedsMe => {
                        self.factory.project_filter = None;
                        self.factory.needs_me_only = true;
                    }
                }
                // Board helpers read the filter from the state's UI copy.
                self.state.ui.factory = self.factory.clone();
                reset(self);
                let label = runs::filter_label(&self.state);
                self.notice(format!("Filter: {label}"));
            }
            Action::BoardLess | Action::BoardMore => match self.factory.view {
                3 => {
                    self.board.zoom = if a == Action::BoardLess {
                        (self.board.zoom + 1).min(TIMELINE_ZOOMS.len() - 1)
                    } else {
                        self.board.zoom.saturating_sub(1)
                    };
                }
                4 => {
                    let cur = self.worker_slots() as i32;
                    let next =
                        (cur + if a == Action::BoardMore { 1 } else { -1 }).clamp(1, 16) as u8;
                    if next as i32 != cur {
                        self.state.worker_slots = next;
                        self.send(ClientMsg::SetWorkerSlots(next));
                        self.notice(format!("Worker slots: {next}"));
                    }
                }
                _ => self.notice("-/+ zoom the timeline (3) or change worker slots (4)"),
            },
            _ => {}
        }
    }

    // ---- modals ----

    pub(super) fn factory_modal_key(&mut self, modal: Modal, ev: KeyEvent) -> Option<Modal> {
        let esc = ev.code == KeyCode::Esc;
        match modal {
            Modal::Text {
                title,
                lines,
                scroll,
            } => {
                let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
                let max = lines.len().saturating_sub(1);
                let scroll = match ev.code {
                    KeyCode::Esc | KeyCode::Char('q') => return None,
                    KeyCode::Char('j') | KeyCode::Down => (scroll + 1).min(max),
                    KeyCode::Char('k') | KeyCode::Up => scroll.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => (scroll + 20).min(max),
                    KeyCode::Char('d') if ctrl => (scroll + 20).min(max),
                    KeyCode::PageUp => scroll.saturating_sub(20),
                    KeyCode::Char('u') if ctrl => scroll.saturating_sub(20),
                    KeyCode::Char('g') | KeyCode::Home => 0,
                    KeyCode::Char('G') | KeyCode::End => max,
                    _ => scroll,
                };
                Some(Modal::Text {
                    title,
                    lines,
                    scroll,
                })
            }
            Modal::Message {
                run_id,
                pane_id,
                target,
                mut input,
            } => {
                if esc {
                    return None;
                }
                if !is_submit(&ev) {
                    input.handle_key(&ev);
                    return Some(Modal::Message {
                        run_id,
                        pane_id,
                        target,
                        input,
                    });
                }
                let text = input.value().trim().to_string();
                if text.is_empty() {
                    self.notice("Write a message first");
                    return Some(Modal::Message {
                        run_id,
                        pane_id,
                        target,
                        input,
                    });
                }
                self.send(ClientMsg::MessageAgent {
                    run_id,
                    pane_id,
                    text,
                });
                self.notice(format!("Sent to {target}"));
                None
            }
            Modal::Answer {
                run_id,
                pane_id,
                agent,
                question,
                options,
                mut input,
            } => match ev.code {
                KeyCode::Esc => None,
                KeyCode::Enter => {
                    let typed = input.value().trim().to_string();
                    if typed.is_empty() {
                        return Some(Modal::Answer {
                            run_id,
                            pane_id,
                            agent,
                            question,
                            options,
                            input,
                        });
                    }
                    let text = expand_option(&typed, &options);
                    self.send(ClientMsg::AnswerAgent {
                        run_id,
                        pane_id,
                        text,
                    });
                    self.notice(format!("Answered {agent}"));
                    None
                }
                _ => {
                    input.handle_key(&ev);
                    Some(Modal::Answer {
                        run_id,
                        pane_id,
                        agent,
                        question,
                        options,
                        input,
                    })
                }
            },
            Modal::Note {
                run_id,
                kind,
                mut input,
            } => {
                if esc {
                    return None;
                }
                if !is_submit(&ev) {
                    input.handle_key(&ev);
                    return Some(Modal::Note {
                        run_id,
                        kind,
                        input,
                    });
                }
                let note = input.value().trim().to_string();
                if note.is_empty() {
                    self.notice("Write a note first");
                    return Some(Modal::Note {
                        run_id,
                        kind,
                        input,
                    });
                }
                match kind {
                    NoteKind::SendBack => {
                        self.send(ClientMsg::Gate {
                            run_id,
                            action: GateAction::SendBack { note },
                        });
                        self.notice("Sent back to the workers");
                    }
                    NoteKind::PrNote => {
                        let r = self.state.run(&run_id)?;
                        let mut d = self.pr_draft(r);
                        d.body = format!("{}\n\n**Note:** {note}", d.body.trim_end());
                        self.gate_drafts.insert(run_id, d);
                        self.notice("Note added to the PR body");
                    }
                }
                None
            }
            Modal::EditPr {
                run_id,
                mut title,
                mut body,
                mut body_focus,
            } => {
                if esc {
                    self.notice("Edit discarded");
                    return None;
                }
                if is_submit(&ev) {
                    let d = PrDraft {
                        title: title.value().trim().to_string(),
                        body: body.value(),
                    };
                    self.gate_drafts.insert(run_id, d);
                    self.notice("PR draft updated (approve to create it)");
                    return None;
                }
                match ev.code {
                    KeyCode::Tab | KeyCode::BackTab => body_focus = !body_focus,
                    KeyCode::Enter if !body_focus => body_focus = true,
                    _ if body_focus => {
                        body.handle_key(&ev);
                    }
                    _ => {
                        title.handle_key(&ev);
                    }
                }
                Some(Modal::EditPr {
                    run_id,
                    title,
                    body,
                    body_focus,
                })
            }
            Modal::Escalation { run_id } => {
                let syna_failed = self
                    .state
                    .run(&run_id)
                    .is_some_and(|r| r.syna.error.is_some());
                let extra = self
                    .state
                    .run(&run_id)
                    .is_some_and(|r| r.offers_extra_round());
                let action = match ev.code {
                    KeyCode::Char('r') if !syna_failed && extra => EscalationAction::ExtraRound,
                    KeyCode::Char('t') if syna_failed => EscalationAction::RetryReview,
                    KeyCode::Char('b') if syna_failed => EscalationAction::BuiltinReview,
                    KeyCode::Char('g') => EscalationAction::ToGate,
                    KeyCode::Char('X' | 'a') => {
                        return Some(Modal::Confirm(Confirm {
                            prompt: "Abort this run? Agents are stopped. [y/N]".into(),
                            yes: ConfirmAction::AbortRun(run_id),
                            no: None,
                            default_yes: false,
                        }));
                    }
                    KeyCode::Esc => return None,
                    _ => return Some(Modal::Escalation { run_id }),
                };
                self.send(ClientMsg::Escalation { run_id, action });
                None
            }
            Modal::ApproveFindings {
                run_id,
                mut items,
                mut cursor,
                mut detail,
            } => {
                let n = items.len();
                if ev.code == KeyCode::Enter {
                    let skip: Vec<Id> =
                        items.iter().filter(|i| !i.1).map(|i| i.0.clone()).collect();
                    let kept = n - skip.len();
                    self.notice(if kept == 0 {
                        "All findings skipped".to_string()
                    } else {
                        format!(
                            "{kept} finding(s) sent to the workers, {} skipped",
                            skip.len()
                        )
                    });
                    self.send(ClientMsg::ApproveFindings { run_id, skip });
                    return None;
                }
                let toggle = |items: &mut Vec<(Id, bool)>, cursor: usize| {
                    if let Some(it) = items.get_mut(cursor) {
                        it.1 = !it.1;
                    }
                };
                match detail {
                    None => match ev.code {
                        KeyCode::Esc => return None,
                        KeyCode::Down | KeyCode::Char('j') if n > 0 => cursor = (cursor + 1) % n,
                        KeyCode::Up | KeyCode::Char('k') if n > 0 => cursor = (cursor + n - 1) % n,
                        KeyCode::Char(' ') => toggle(&mut items, cursor),
                        KeyCode::Char('a') => items.iter_mut().for_each(|i| i.1 = true),
                        KeyCode::Char('s') => items.iter_mut().for_each(|i| i.1 = false),
                        KeyCode::Char('v' | 'l') | KeyCode::Right | KeyCode::Tab if n > 0 => {
                            detail = Some(0)
                        }
                        _ => {}
                    },
                    Some(scroll) => match ev.code {
                        KeyCode::Esc
                        | KeyCode::Char('q' | 'v' | 'h')
                        | KeyCode::Left
                        | KeyCode::Tab => detail = None,
                        KeyCode::Down | KeyCode::Char('j') => {
                            detail = Some(scroll.saturating_add(1))
                        }
                        KeyCode::Up | KeyCode::Char('k') => detail = Some(scroll.saturating_sub(1)),
                        KeyCode::PageDown => detail = Some(scroll.saturating_add(10)),
                        KeyCode::PageUp => detail = Some(scroll.saturating_sub(10)),
                        KeyCode::Char('n' | ']') if n > 0 => {
                            cursor = (cursor + 1) % n;
                            detail = Some(0);
                        }
                        KeyCode::Char('p' | '[') if n > 0 => {
                            cursor = (cursor + n - 1) % n;
                            detail = Some(0);
                        }
                        KeyCode::Char(' ') => toggle(&mut items, cursor),
                        _ => {}
                    },
                }
                Some(Modal::ApproveFindings {
                    run_id,
                    items,
                    cursor,
                    detail,
                })
            }
            Modal::Plan { run_id, scroll } => {
                self.state.run(&run_id)?;
                let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
                let scroll = match ev.code {
                    KeyCode::Esc | KeyCode::Char('q') => return None,
                    KeyCode::Char('j') | KeyCode::Down => scroll.saturating_add(1),
                    KeyCode::Char('k') | KeyCode::Up => scroll.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => scroll.saturating_add(20),
                    KeyCode::Char('d') if ctrl => scroll.saturating_add(20),
                    KeyCode::PageUp => scroll.saturating_sub(20),
                    KeyCode::Char('u') if ctrl => scroll.saturating_sub(20),
                    KeyCode::Char('g') | KeyCode::Home => 0,
                    KeyCode::Char('G') | KeyCode::End => usize::MAX,
                    _ => scroll,
                };
                Some(Modal::Plan { run_id, scroll })
            }
            Modal::FollowUp { run_id } => {
                let accept = match ev.code {
                    KeyCode::Char('a' | 'y') | KeyCode::Enter => true,
                    KeyCode::Char('r' | 'n') => false,
                    KeyCode::Esc => return None,
                    _ => return Some(Modal::FollowUp { run_id }),
                };
                self.notice(if accept {
                    "Follow-up round confirmed"
                } else {
                    "Follow-up plan declined"
                });
                self.send(ClientMsg::FollowUp { run_id, accept });
                None
            }
            Modal::Respond { run_id, mut picker } => match picker.handle_key(&ev) {
                PickerOutcome::Chosen(p) => {
                    if let Some(r) = self.state.run(&run_id).cloned() {
                        self.open_pending(&r, run_id, p);
                    }
                    self.modal.take()
                }
                PickerOutcome::Cancel => None,
                PickerOutcome::Continue => Some(Modal::Respond { run_id, picker }),
            },
            Modal::RunOptions { run_id, mut picker } => match picker.handle_key(&ev) {
                PickerOutcome::Chosen(opt) => {
                    let (msg, note) = match opt {
                        RunOption::SkipReview(skip) => (
                            ClientMsg::SetRunOptions {
                                run_id,
                                skip_review: Some(skip),
                                target: None,
                                approve_findings: None,
                            },
                            if skip {
                                "Review turned off for the rest of this run"
                            } else {
                                "Review turned on"
                            },
                        ),
                        RunOption::ApproveFindings(on) => (
                            ClientMsg::SetRunOptions {
                                run_id,
                                skip_review: None,
                                target: None,
                                approve_findings: Some(on),
                            },
                            if on {
                                "Review follow-ups: you approve each round"
                            } else {
                                "Review follow-ups: automatic"
                            },
                        ),
                        RunOption::Target(t) => (
                            ClientMsg::SetRunOptions {
                                run_id,
                                skip_review: None,
                                target: Some(t),
                                approve_findings: None,
                            },
                            if t == Target::Pr {
                                "Merge plan: open a pull request"
                            } else {
                                "Merge plan: merge locally"
                            },
                        ),
                    };
                    self.send(msg);
                    self.notice(note);
                    None
                }
                PickerOutcome::Cancel => None,
                PickerOutcome::Continue => Some(Modal::RunOptions { run_id, picker }),
            },
            other => Some(other),
        }
    }

    // ---- palette ----

    pub(super) fn palette(&self) -> Palette {
        use Action::*;
        let mut list: Vec<&Run> = self.state.runs.iter().collect();
        list.sort_by_key(|r| (r.is_closed(), !r.needs_you()));
        let runs = list
            .iter()
            .map(|r| {
                let proj = self
                    .state
                    .project(&r.project_id)
                    .map(|p| p.name.as_str())
                    .unwrap_or("?");
                PaletteRun {
                    id: r.id.clone(),
                    project_id: r.project_id.clone(),
                    label: format!("{}  {}  · {proj} · {}", r.short_id(), r.title, r.label()),
                }
            })
            .collect();
        let fmt = |a: Action| {
            let keys = self.keymap.keys_for(a).join(", ");
            (format!("{:<48} {keys}", a.description()), a)
        };
        let (run_title, run_actions) = match self.selected_run() {
            Some(r) => {
                let mut acts = match runs::screen_for(r) {
                    RunScreen::Intake => vec![IntakeSubmit, IntakeAssume, IntakeReject],
                    RunScreen::Gate if r.target == Target::LocalMerge => {
                        vec![
                            GateApprove,
                            GateSendBack,
                            GateEdit,
                            GateNote,
                            GateDiff,
                            GateDiscard,
                        ]
                    }
                    RunScreen::Gate => vec![
                        GateApprove,
                        GateDraft,
                        GateSendBack,
                        GateEdit,
                        GateNote,
                        GateDiff,
                        GateDiscard,
                    ],
                    RunScreen::Run => vec![],
                };
                if r.stage.is_finished() && !r.archived {
                    acts.insert(0, RunAbort);
                }
                acts.extend([
                    RunAttach,
                    RunOrchestrator,
                    RunReviewer,
                    RunMessage,
                    RunAnswer,
                    RunQuestionPane,
                    RunDiff,
                    RunPlan,
                    RunOpenWorktree,
                    RunFullReview,
                    RunOverride,
                    RunPause,
                ]);
                if !r.stage.is_finished() {
                    acts.push(RunAbort);
                }
                (
                    Some(format!("{} {}", r.short_id(), r.title)),
                    acts.into_iter().map(fmt).collect(),
                )
            }
            None => (None, vec![]),
        };
        let pane_screen = self.screen() == Screen::Pane;
        let hub_screen = self.screen() == Screen::Hub;
        let commands = Action::all()
            .into_iter()
            .filter(|a| match a.context() {
                Ctx::Global => !matches!(a, GotoProject(_) | Back | SelectNext | SelectPrev),
                Ctx::Session => pane_screen && !matches!(a, Pane(_)),
                Ctx::Hub => hub_screen && !matches!(a, HubCard(_)),
                Ctx::Board => matches!(a, BoardView(_)),
                _ => false,
            })
            .map(fmt)
            .collect();
        let scope = self
            .selected_project()
            .map(|p| (p.id.clone(), p.name.clone()));
        crate::palette::Palette::new(runs, run_title, run_actions, commands, scope)
    }
}

/// Scroll keys of a view anchored at its end: `up` counts the lines (of `n`) scrolled up
/// from it. Returns false for other keys.
pub(super) fn scroll_up_key(ev: &KeyEvent, up: &mut usize, n: usize) -> bool {
    let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
    let max = n.saturating_sub(1);
    *up = match ev.code {
        KeyCode::Char('k') | KeyCode::Up => (*up + 1).min(max),
        KeyCode::Char('j') | KeyCode::Down => up.saturating_sub(1),
        KeyCode::PageUp => (*up + 10).min(max),
        KeyCode::Char('u') if ctrl => (*up + 10).min(max),
        KeyCode::PageDown => up.saturating_sub(10),
        KeyCode::Char('d') if ctrl => up.saturating_sub(10),
        KeyCode::Char('g') => max,
        KeyCode::Char('G') => 0,
        _ => return false,
    };
    true
}

/// Something a run waits on that the user can respond to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    Escalation,
    /// An agent question, by the asking pane.
    Question(Id),
    FollowUp,
    /// Review findings waiting for approval.
    Findings,
}

/// Everything the run waits on: escalation, then agent questions (the one shown first, the
/// rest oldest-first), then the follow-up plan.
fn pending_items(r: &Run, focused: Option<usize>) -> Vec<(String, Pending)> {
    let mut items = vec![];
    if r.blocker == Some(Blocker::Findings) {
        items.push((
            "Review findings: choose which to act on".to_string(),
            Pending::Findings,
        ));
    }
    if r.blocker == Some(Blocker::Escalation) {
        let label = if r.syna.error.is_some() {
            "Escalation: syna review failed: retry / built-in reviewer / gate / abort"
        } else {
            "Escalation: decide extra round / gate / abort"
        };
        items.push((label.to_string(), Pending::Escalation));
    }
    let shown = runs::shown_question(r, focused).map(|q| q.pane_id.clone());
    let mut qs: Vec<_> = r.agent_questions.iter().collect();
    qs.sort_by_key(|q| (shown.as_ref() != Some(&q.pane_id), q.at));
    for q in qs {
        let text: String = q
            .text
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect();
        let more = if q.text.chars().count() > text.chars().count() {
            "…"
        } else {
            ""
        };
        let suffix = if q.kind == AskKind::Permission {
            " (answer in its pane)"
        } else {
            ""
        };
        items.push((
            format!("{}: {text}{more}{suffix}", r.agent_name(&q.pane_id)),
            Pending::Question(q.pane_id.clone()),
        ));
    }
    if r.pending_plan.is_some() {
        items.push((
            "Follow-up plan from the orchestrator".to_string(),
            Pending::FollowUp,
        ));
    }
    items
}

impl App {
    /// Open the response modal (or notice) for one pending item.
    fn open_pending(&mut self, r: &Run, run_id: Id, p: Pending) {
        match p {
            Pending::Escalation => self.modal = Some(Modal::Escalation { run_id }),
            Pending::FollowUp => self.modal = Some(Modal::FollowUp { run_id }),
            Pending::Findings => {
                let items: Vec<(Id, bool)> = r
                    .findings_to_approve()
                    .iter()
                    .map(|f| (f.id.clone(), true))
                    .collect();
                if items.is_empty() {
                    return self.notice("No findings to approve");
                }
                self.modal = Some(Modal::ApproveFindings {
                    run_id,
                    items,
                    cursor: 0,
                    detail: None,
                });
            }
            Pending::Question(pane) => {
                let Some(q) = r.agent_question(&pane) else {
                    return self.notice("No agent is asking anything");
                };
                if q.kind == AskKind::Permission {
                    let k = self
                        .keymap
                        .keys_for(Action::RunQuestionPane)
                        .first()
                        .cloned()
                        .unwrap_or_default();
                    let name = r.agent_name(&q.pane_id);
                    self.notice(format!(
                        "{name} is at a prompt that only its pane can answer: {k} goes there"
                    ));
                } else {
                    self.modal = Some(Modal::Answer {
                        run_id,
                        pane_id: q.pane_id.clone(),
                        agent: r.agent_name(&q.pane_id),
                        question: q.text.clone(),
                        options: q.options.clone(),
                        input: TextInput::default(),
                    });
                }
            }
        }
    }
}

/// The options picker for a run: review on/off, and (until landing starts) the merge plan.
fn run_options_picker(r: &Run) -> Picker<RunOption> {
    use crate::factory::Stage;
    let mut items = vec![];
    if r.skip_review {
        items.push(("Turn review on".to_string(), RunOption::SkipReview(false)));
    } else {
        items.push(("Turn review off".to_string(), RunOption::SkipReview(true)));
    }
    let over = matches!(r.stage, Stage::Done | Stage::Failed | Stage::Discarded);
    if !r.skip_review && !over {
        items.push(if r.approve_findings {
            (
                "Send review follow-ups automatically".to_string(),
                RunOption::ApproveFindings(false),
            )
        } else {
            (
                "Approve review follow-ups".to_string(),
                RunOption::ApproveFindings(true),
            )
        });
    }
    let landing = over || (r.stage == Stage::Gate && r.blocker.is_none());
    if !r.in_place && !landing {
        let mark = |t| if r.target == t { "  (current)" } else { "" };
        items.push((
            format!("Merge plan: open a pull request{}", mark(Target::Pr)),
            RunOption::Target(Target::Pr),
        ));
        items.push((
            format!(
                "Merge plan: merge into {} locally{}",
                base_label(r),
                mark(Target::LocalMerge)
            ),
            RunOption::Target(Target::LocalMerge),
        ));
    }
    let current = r.target;
    Picker::new("Run options", items)
        .with_cursor_on(move |o| matches!(o, RunOption::Target(t) if *t == current))
}

/// A single letter naming an option (`a` = first) stands for that option's label.
fn expand_option(typed: &str, options: &[String]) -> String {
    let mut chars = typed.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && c.is_ascii_alphabetic()
        && let Some(o) = options.get((c.to_ascii_lowercase() as u8 - b'a') as usize)
    {
        return o.clone();
    }
    typed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::app_with;
    use crate::palette::{PaletteItem, Section};
    use crate::sidebar::tests::factory_state;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn alt_enter() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)
    }
    fn app() -> App {
        let mut st = factory_state();
        st.ui.selected_session = Some("s1".into());
        app_with(st)
    }
    fn select(app: &mut App, run: &str) {
        app.set_sel(Sel::Run(run.into()));
        app.outbox.clear();
    }

    /// Every run screen (run, intake, gate) shows the pipeline bar under the header.
    #[test]
    fn pipeline_bar_shows_on_every_run_screen() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut app = app();
        app.set_term_size(140, 40);
        for (sel, screen) in [
            (Sel::Run("r1aaaaaa".into()), Screen::Run),
            (Sel::Run("r2bbbbbb".into()), Screen::Intake),
            (Sel::Inbox("r3cccccc".into()), Screen::Gate),
        ] {
            app.set_sel(sel);
            assert_eq!(app.screen(), screen);
            let mut t = Terminal::new(TestBackend::new(140, 40)).unwrap();
            t.draw(|f| crate::ui::draw(f, &app)).unwrap();
            let buf = t.backend().buffer();
            let text: String = (0..40)
                .map(|y| (0..140).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
                .collect();
            let bar = text
                .lines()
                .find(|l| l.contains("stage ") && l.contains("/5"))
                .unwrap_or_else(|| {
                    panic!("{screen:?}: no pipeline bar\n{text}");
                });
            for s in crate::factory::Stage::PIPELINE {
                assert!(
                    bar.contains(s.label()),
                    "{screen:?}: {} missing from {bar}",
                    s.label()
                );
            }
        }
    }

    #[test]
    fn selecting_a_run_picks_the_screen() {
        let mut app = app();
        assert_eq!(app.screen(), Screen::Pane);
        select(&mut app, "r1aaaaaa");
        assert_eq!(app.screen(), Screen::Run);
        assert!(app.attached.is_none(), "run screens detach from panes");
        select(&mut app, "r2bbbbbb");
        assert_eq!(app.screen(), Screen::Intake);
        app.set_sel(Sel::Inbox("r3cccccc".into()));
        assert_eq!(app.screen(), Screen::Gate);
        // Stage Gate without a blocker still opens the gate.
        let mut st = app.state.clone();
        st.runs[2].blocker = None;
        app.handle_server(crate::protocol::ServerMsg::State(st));
        assert_eq!(app.screen(), Screen::Gate);
        app.set_sel(Sel::Board);
        assert_eq!(app.screen(), Screen::Board);
    }

    #[test]
    fn n_jumps_to_needs_you() {
        let mut app = app();
        // Oldest first: r3 (gate), then r2 (questions), then the waiting session s1.
        app.handle_key(key('n'));
        assert_eq!(app.sel, Some(Sel::Run("r3cccccc".into())));
        app.handle_key(key('n'));
        assert_eq!(app.sel, Some(Sel::Run("r2bbbbbb".into())));
        app.handle_key(key('n'));
        assert_eq!(app.sel, Some(Sel::Session("s1".into())));
        app.handle_key(key('n'));
        assert_eq!(app.sel, Some(Sel::Run("r3cccccc".into())));
        // From the inbox row it continues with the next one.
        app.set_sel(Sel::Inbox("r3cccccc".into()));
        app.handle_key(key('n'));
        assert_eq!(app.sel, Some(Sel::Run("r2bbbbbb".into())));
    }

    #[test]
    fn intake_answer_and_assume() {
        let mut app = app();
        select(&mut app, "r2bbbbbb");
        // q1: pick b (advances to q2), q2 has no options: type a free-text answer.
        app.handle_key(key('b'));
        app.handle_key(code(KeyCode::Enter));
        for c in "settings page".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(alt_enter());
        match app.outbox.last() {
            Some(ClientMsg::AnswerIntake {
                run_id,
                answers,
                mode: AnswerMode::Answer,
            }) => {
                assert_eq!(run_id, "r2bbbbbb");
                assert_eq!(
                    answers,
                    &vec![
                        ("q1".to_string(), "no, toggle only".to_string()),
                        ("q2".to_string(), "settings page".to_string())
                    ]
                );
            }
            m => panic!("unexpected {m:?}"),
        }

        // Submitting with a question unanswered is refused; assume sends what's there.
        app.outbox.clear();
        app.handle_key(key('a'));
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.outbox.is_empty());
        assert!(app.notice.as_ref().unwrap().error);
        app.handle_key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::AnswerIntake { mode: AnswerMode::Assume, answers, .. })
                if answers == &vec![("q1".to_string(), "yes".to_string())]));

        // Reject asks first.
        app.outbox.clear();
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::SHIFT));
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        app.handle_key(key('y'));
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::AnswerIntake { mode: AnswerMode::Reject, answers, .. }) if answers.is_empty()));
    }

    #[test]
    fn gate_approve_carries_edited_draft() {
        let mut app = app();
        select(&mut app, "r3cccccc");
        app.handle_key(key('e'));
        assert!(matches!(app.modal, Some(Modal::EditPr { .. })));
        // Title: append, then Tab to the body and add a line.
        for c in " v2".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(code(KeyCode::Tab));
        app.handle_key(code(KeyCode::Enter));
        for c in "Closes LIN-1".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.modal.is_none());
        // A note is appended to the edited body.
        app.handle_key(key('c'));
        for c in "check perf".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(alt_enter());
        app.handle_key(alt_enter()); // approve
        match app.outbox.last() {
            Some(ClientMsg::Gate {
                run_id,
                action: GateAction::Approve { title, body },
            }) => {
                assert_eq!(run_id, "r3cccccc");
                assert_eq!(title, "Add request metrics v2");
                assert_eq!(
                    body,
                    "Adds metrics.\n\nAssumptions: none\nCloses LIN-1\n\n**Note:** check perf"
                );
            }
            m => panic!("unexpected {m:?}"),
        }
        assert!(app.gate_drafts.is_empty());

        // Send back asks for a note; discard confirms.
        app.handle_key(key('s'));
        for c in "add tests".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(alt_enter());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::Gate { action: GateAction::SendBack { note }, .. }) if note == "add tests"));
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        app.handle_key(key('y'));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::Gate {
                action: GateAction::Discard,
                ..
            })
        ));
    }

    fn ask(app: &mut App, pane: &str, kind: AskKind, options: &[&str], at: u64) {
        let r = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap();
        r.agent_questions.push(crate::factory::AgentQuestion {
            pane_id: pane.into(),
            kind,
            text: "Which db?".into(),
            options: options.iter().map(|o| o.to_string()).collect(),
            at,
        });
    }

    #[test]
    fn answering_an_agent_question() {
        let mut app = app();
        ask(
            &mut app,
            "r1-w1",
            AskKind::Dialog,
            &["Postgres", "SQLite"],
            5,
        );
        select(&mut app, "r1aaaaaa");
        // A single letter expands to that option's label.
        app.handle_key(key('a'));
        assert!(matches!(app.modal, Some(Modal::Answer { .. })));
        app.handle_key(key('b'));
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::AnswerAgent { pane_id, text, .. }) if pane_id == "r1-w1" && text == "SQLite"));
        // Free text passes through unchanged.
        app.handle_key(key('a'));
        for c in "use mysql".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::AnswerAgent { text, .. }) if text == "use mysql"));
        // Esc cancels without sending.
        app.outbox.clear();
        app.handle_key(key('a'));
        app.handle_key(key('x'));
        app.handle_key(code(KeyCode::Esc));
        assert!(app.modal.is_none() && app.outbox.is_empty());
    }

    #[test]
    fn permission_question_cannot_be_answered_from_mimir() {
        let mut app = app();
        ask(&mut app, "r1-w1", AskKind::Permission, &[], 5);
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('a'));
        assert!(app.modal.is_none());
        assert!(app.outbox.is_empty());
        assert!(app.notice.as_ref().unwrap().text.contains("pane"));
    }

    #[test]
    fn focused_workers_question_wins() {
        let mut app = app();
        ask(&mut app, "r1-w1", AskKind::Stopped, &[], 10);
        ask(&mut app, "r1-w2", AskKind::Stopped, &[], 20);
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('2')); // focus worker-2
        app.handle_key(key('a'));
        // Two questions: the picker lists the focused worker's first.
        assert!(matches!(app.modal, Some(Modal::Respond { .. })));
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Answer { .. })));
        app.handle_key(key('x'));
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::AnswerAgent { pane_id, .. }) if pane_id == "r1-w2"));
    }

    #[test]
    fn question_pane_attaches_to_the_oldest_asker() {
        let mut app = app();
        ask(&mut app, "r1-w2", AskKind::Stopped, &[], 20);
        ask(&mut app, "r1-w1", AskKind::Stopped, &[], 10);
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('w'));
        assert_eq!(app.attached.as_deref(), Some("r1-w1"));
    }

    #[test]
    fn run_screen_actions() {
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        // 2 focuses worker-2; 2 again attaches to its pane (pane view); esc returns.
        app.handle_key(key('2'));
        assert_eq!(app.run_ui.as_ref().unwrap().worker, Some(1));
        app.handle_key(key('2'));
        assert_eq!(app.screen(), Screen::Pane);
        assert_eq!(app.attached.as_deref(), Some("r1-w2"));
        assert!(
            app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::Attach { pane_id } if pane_id == "r1-w2"))
        );
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.screen(), Screen::Run);
        assert!(app.attached.is_none());
        // With a worker focused, the message still goes to the orchestrator.
        app.handle_key(key('m'));
        for c in "hi".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(alt_enter());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::MessageAgent { pane_id, text, .. }) if pane_id == "r1-orch" && text == "hi"));
        // Override the selected (first) finding; the overridden one is refused.
        app.handle_key(key('x'));
        assert!(
            matches!(app.outbox.last(), Some(ClientMsg::OverrideFinding { finding_id, .. }) if finding_id == "f1")
        );
        app.handle_key(code(KeyCode::Tab));
        app.handle_key(code(KeyCode::Tab));
        app.outbox.clear();
        app.handle_key(key('x'));
        assert!(app.outbox.is_empty());
        // Pause, full review, abort (confirmed).
        app.handle_key(key('p'));
        app.handle_key(key('R'));
        app.handle_key(key('X'));
        app.handle_key(key('y'));
        let kinds: Vec<&str> = app
            .outbox
            .iter()
            .map(|m| match m {
                ClientMsg::PauseRun { .. } => "pause",
                ClientMsg::FullReview { .. } => "review",
                ClientMsg::AbortRun { .. } => "abort",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["pause", "review", "abort"]);
        // r attaches to the reviewer; leader from normal mode returns to the run.
        app.handle_key(key('r'));
        assert_eq!(app.attached.as_deref(), Some("r1-rev"));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        assert_eq!(app.screen(), Screen::Run);
        // o opens a shell in the worktree: AddPane, then the new pane is shown from the run.
        app.outbox.clear();
        app.handle_key(key('o'));
        assert!(
            matches!(&app.outbox[0], ClientMsg::AddPane { session_id, pane: NewPane::Shell } if session_id == "rs1")
        );
        let mut st = app.state.clone();
        let mut sh = crate::sidebar::tests::pane("r1-sh", crate::model::Status::Idle, None);
        sh.kind = crate::model::PaneKind::Shell;
        st.session_mut("rs1").unwrap().panes.push(sh);
        app.handle_server(crate::protocol::ServerMsg::State(st));
        assert_eq!(app.attached.as_deref(), Some("r1-sh"));
        assert_eq!(app.sel, Some(Sel::Run("r1aaaaaa".into())));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        // Syna-reviewed run without a reviewer pane: r opens (then reuses) a syna pane.
        let mut st = app.state.clone();
        {
            let r = st.runs.iter_mut().find(|r| r.id == "r1aaaaaa").unwrap();
            r.reviewer = crate::factory::RunReviewer::Syna;
            r.reviewer_pane = None;
            r.syna.review_id = Some("rv1".into());
        }
        app.handle_server(crate::protocol::ServerMsg::State(st));
        app.outbox.clear();
        app.handle_key(key('r'));
        assert!(matches!(
            &app.outbox[0],
            ClientMsg::AddPane { session_id, pane: NewPane::Review(crate::protocol::ReviewTool::Syna) } if session_id == "rs1"
        ));
        let mut st = app.state.clone();
        let mut sy = crate::sidebar::tests::pane("r1-syna", crate::model::Status::Idle, None);
        sy.kind = crate::model::PaneKind::Shell;
        sy.title = "syna".into();
        st.session_mut("rs1").unwrap().panes.push(sy);
        app.handle_server(crate::protocol::ServerMsg::State(st));
        assert_eq!(app.attached.as_deref(), Some("r1-syna"));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        app.outbox.clear();
        app.handle_key(key('r'));
        assert!(
            !app.outbox
                .iter()
                .any(|m| matches!(m, ClientMsg::AddPane { .. }))
        );
        assert_eq!(app.attached.as_deref(), Some("r1-syna"));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        // o still attaches to the worktree shell, not the syna pane.
        app.handle_key(key('o'));
        assert_eq!(app.attached.as_deref(), Some("r1-sh"));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        // Esc from the run screen goes to the board.
        app.handle_key(code(KeyCode::Esc));
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.screen(), Screen::Board);
    }

    #[test]
    fn run_message_modal_is_multiline() {
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('m'));
        assert!(matches!(app.modal, Some(Modal::Message { .. })));
        app.handle_key(key('a'));
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(key('b'));
        assert!(matches!(app.modal, Some(Modal::Message { .. })));
        app.handle_paste("c\nd");
        app.handle_key(alt_enter());
        assert!(app.modal.is_none());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::MessageAgent { text, .. }) if text == "a\nbc\nd"));
    }

    #[test]
    fn board_cycles_views_like_panes() {
        let mut app = app();
        app.handle_key(key('g'));
        app.handle_key(key('b'));
        assert_eq!(app.factory.view, 2);
        app.handle_key(key('l'));
        assert_eq!(app.factory.view, 3);
        app.handle_key(key(']'));
        assert_eq!(app.factory.view, 4);
        app.handle_key(code(KeyCode::Tab));
        assert_eq!(app.factory.view, 1, "wraps around");
        app.handle_key(key('h'));
        assert_eq!(app.factory.view, 4);
        app.handle_key(key('['));
        assert_eq!(app.factory.view, 3);
    }

    #[test]
    fn board_navigation_and_slots() {
        let mut app = app();
        app.handle_key(key('g'));
        app.handle_key(key('b'));
        assert_eq!(app.screen(), Screen::Board);
        assert_eq!(app.factory.view, 2);
        // Pipeline view: inbox first (r3, r2), then rows. Enter to get inside it.
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.board.focus, BoardFocus::Content);
        assert_eq!(app.board_selected_run().as_deref(), Some("r3cccccc"));
        app.handle_key(key('j'));
        assert_eq!(app.board_selected_run().as_deref(), Some("r2bbbbbb"));
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Intake);
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(
            app.board.focus,
            BoardFocus::Content,
            "back to where we were"
        );
        // Kanban: l moves to the Intake column.
        app.handle_key(key('1'));
        app.handle_key(key('l'));
        assert_eq!(app.board_selected_run().as_deref(), Some("r2bbbbbb"));
        // Lanes: + adds a slot.
        app.handle_key(key('4'));
        app.outbox.clear();
        app.handle_key(key('+'));
        assert!(matches!(app.outbox[0], ClientMsg::SetWorkerSlots(4)));
        // Filter cycles through projects, needs me, all.
        app.handle_key(key('2'));
        app.handle_key(key('f'));
        assert_eq!(app.factory.project_filter.as_deref(), Some("p1"));
        app.handle_key(key('f'));
        app.handle_key(key('f'));
        assert!(app.factory.needs_me_only);
        app.tick(std::time::Instant::now() + std::time::Duration::from_secs(1));
        assert!(app.outbox.iter().any(|m| matches!(m, ClientMsg::UpdateUi(u) if u.factory.needs_me_only && u.factory.view == 2)));
    }

    #[test]
    fn board_focus_levels() {
        let mut app = app();
        app.handle_key(key('g'));
        app.handle_key(key('b'));
        assert_eq!(app.board.focus, BoardFocus::Sidebar);
        // Up/down at the sidebar level move the sidebar, not a board cursor.
        app.handle_key(code(KeyCode::Down));
        assert_ne!(app.sel, Some(Sel::Board));
        app.handle_key(code(KeyCode::Up));
        assert_eq!(app.sel, Some(Sel::Board));
        // h/l switch views right from the sidebar.
        app.handle_key(key('l'));
        assert_eq!(app.factory.view, 3);
        // One enter goes inside the view: j stays on the board, h scrolls the timeline.
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.board.focus, BoardFocus::Content);
        app.handle_key(key('j'));
        assert_eq!(app.sel, Some(Sel::Board));
        app.handle_key(key('h'));
        assert_eq!(app.factory.view, 3);
        // Number keys still switch views from inside.
        app.handle_key(key('4'));
        assert_eq!(
            (app.factory.view, app.board.focus),
            (4, BoardFocus::Content)
        );
        // Esc and the leader both come back out.
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.board.focus, BoardFocus::Sidebar);
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        assert_eq!(app.board.focus, BoardFocus::Sidebar);
        // Leaving the board resets the focus.
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(key('n'));
        app.handle_key(key('g'));
        app.handle_key(key('b'));
        assert_eq!(app.board.focus, BoardFocus::Sidebar);
    }

    #[test]
    fn l_from_the_sidebar_keeps_the_worker() {
        for right in [key('l'), code(KeyCode::Right)] {
            let mut app = app();
            select(&mut app, "r1aaaaaa");
            let worker = |app: &App| app.run_ui_for("r1aaaaaa").worker;
            // Entering selects none; the next one takes the first.
            app.handle_key(right);
            assert_eq!((app.page_focused(), worker(&app)), (true, None));
            app.handle_key(right);
            assert_eq!(worker(&app), Some(0));
            app.handle_key(right);
            assert_eq!(worker(&app), Some(1));
            app.handle_key(code(KeyCode::Esc));
            app.handle_key(right);
            assert_eq!((app.page_focused(), worker(&app)), (true, Some(1)));
        }
    }

    #[test]
    fn only_the_orchestrator_is_written_to() {
        let target = |app: &App| match &app.modal {
            Some(Modal::Message { pane_id, .. }) => pane_id.clone(),
            m => panic!("no message modal: {m:?}"),
        };
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        let orch = app
            .selected_run()
            .unwrap()
            .orchestrator_pane
            .clone()
            .unwrap();
        // l, then m and Enter, reach the orchestrator.
        app.handle_key(key('l'));
        app.handle_key(key('m'));
        assert_eq!(target(&app), orch);
        app.handle_key(code(KeyCode::Esc));
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.attached.as_deref(), Some(orch.as_str()));
        assert!(!app.watch_only());
        app.handle_key(code(KeyCode::Esc));
        // With a worker focused m still does.
        app.handle_key(key('l'));
        app.handle_key(key('m'));
        assert_eq!(target(&app), orch);
        app.handle_key(code(KeyCode::Esc));
        // Its pane can be watched, not typed into.
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.attached.as_deref(), Some("r1-w1"));
        assert!(app.watch_only());
        app.outbox.clear();
        app.handle_key(key('i'));
        app.handle_key(code(KeyCode::Enter));
        app.handle_paste("hello");
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.outbox.is_empty(), "{:?}", app.outbox);
    }

    #[test]
    fn run_page_focus() {
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        let here = Some(Sel::Run("r1aaaaaa".into()));
        let workers = app.selected_run().unwrap().workers.len().min(9);
        let findings = app.selected_run().unwrap().findings.len();
        assert!(workers > 1 && findings > 1);
        // Unfocused j moves the sidebar.
        app.handle_key(key('j'));
        assert_ne!(app.sel, here);
        app.handle_key(key('k'));
        assert_eq!((&app.sel, app.page_focused()), (&here, false));
        // h/l move over the workers, down to none (the orchestrator).
        let ui = |app: &App| app.run_ui_for("r1aaaaaa");
        app.handle_key(key('l'));
        assert_eq!((ui(&app).worker, app.page_focused()), (None, true));
        for _ in 0..workers + 1 {
            app.handle_key(key('l'));
        }
        assert_eq!(ui(&app).worker, Some(workers - 1), "no wrap");
        for _ in 1..workers {
            app.handle_key(key('h'));
        }
        assert_eq!((ui(&app).worker, app.page_focused()), (Some(0), true));
        // The open log keeps h.
        app.handle_key(key('L'));
        app.handle_key(key('h'));
        assert_eq!((ui(&app).worker, app.page_focused()), (Some(0), true));
        app.handle_key(key('L'));
        // From the first worker h clears it and leaves.
        app.handle_key(key('h'));
        assert_eq!((ui(&app).worker, app.page_focused()), (None, false));
        app.handle_key(key('h'));
        app.handle_key(code(KeyCode::Left));
        assert_eq!((&app.sel, &app.page_focus), (&here, &None));
        app.handle_key(key('j'));
        assert_ne!(app.sel, here);
        app.handle_key(key('k'));
        // Without a focused worker it leaves too.
        app.handle_key(code(KeyCode::Tab));
        assert!(app.page_focused());
        app.handle_key(key('h'));
        assert!(!app.page_focused());
        app.handle_key(code(KeyCode::BackTab));
        // j/k move over the findings.
        app.handle_key(key('j'));
        assert_eq!(ui(&app).finding, 1);
        app.handle_key(key('k'));
        app.handle_key(code(KeyCode::Up));
        assert_eq!((ui(&app).finding, &app.sel), (findings - 1, &here));
        // The open log takes j/k first.
        app.handle_key(key('L'));
        app.handle_key(key('k'));
        assert_eq!(ui(&app).finding, findings - 1);
        app.handle_key(code(KeyCode::Esc));
        assert!(app.page_focused() && !ui(&app).log_focus);
        // Without findings j does nothing.
        let mut st = app.state.clone();
        st.runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap()
            .findings
            .clear();
        app.handle_server(crate::protocol::ServerMsg::State(st));
        app.handle_key(key('j'));
        assert_eq!(app.sel, here);
        // Without workers h leaves.
        let mut st = app.state.clone();
        st.runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap()
            .workers
            .clear();
        app.handle_server(crate::protocol::ServerMsg::State(st));
        app.handle_key(key('h'));
        assert!(!app.page_focused());
        app.handle_key(key('l'));
        assert!(app.page_focused());
        // Esc: out of the page, then to the board.
        app.handle_key(code(KeyCode::Esc));
        assert_eq!((app.screen(), app.page_focused()), (Screen::Run, false));
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.screen(), Screen::Board);
    }

    #[test]
    fn intake_and_gate_have_no_page_focus() {
        for (id, screen) in [("r2bbbbbb", Screen::Intake), ("r3cccccc", Screen::Gate)] {
            let mut app = app();
            select(&mut app, id);
            assert_eq!(app.screen(), screen);
            app.handle_key(key('h'));
            app.handle_key(key('l'));
            assert!(!app.page_focused() && app.run_ui.is_none());
            app.handle_key(key('j'));
            assert_ne!(app.sel, Some(Sel::Run(id.into())));
        }
    }

    #[test]
    fn hjkl_move_the_sidebar_on_the_board() {
        let mut app = app();
        app.handle_key(key('g'));
        app.handle_key(key('b'));
        assert_eq!(app.sel, Some(Sel::Board));
        app.handle_key(key('j'));
        assert_ne!(app.sel, Some(Sel::Board));
        app.handle_key(key('k'));
        assert_eq!(app.sel, Some(Sel::Board));
    }

    /// Open the New dialog on the current project and switch it to a builder request
    /// (focus ends on the kind row).
    fn open_builder(app: &mut App) {
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter)); // current project (shop)
        app.handle_key(code(KeyCode::Up)); // kind
        app.handle_key(code(KeyCode::Left)); // builder request
    }
    fn new_modal(app: &App) -> &super::super::NewModal {
        match &app.modal {
            Some(Modal::New(m)) => m,
            m => panic!("no New modal: {m:?}"),
        }
    }

    #[test]
    fn new_request_modal() {
        use super::super::NewField;
        let mut app = app();
        open_builder(&mut app);
        // A new worktree (the fake repo has no checked-out branch, so it is the only
        // option); the test repo has no remote, so local merge is preselected.
        let m = new_modal(&app);
        assert!(!m.in_place());
        assert_eq!(m.target, Target::LocalMerge);
        assert!(!m.skip_review);
        app.handle_key(code(KeyCode::Down)); // target
        app.handle_key(code(KeyCode::Left)); // PR
        assert_eq!(new_modal(&app).target, Target::Pr);
        // A paste outside a text field goes nowhere.
        app.handle_paste("pull\n");
        assert!(new_modal(&app).request.is_blank());
        app.handle_key(code(KeyCode::Down)); // review
        app.handle_key(code(KeyCode::Down)); // reviewer
        app.handle_key(code(KeyCode::Down)); // follow-ups
        assert_eq!(new_modal(&app).focus, NewField::FollowUps);
        app.handle_key(code(KeyCode::Down)); // request
        assert_eq!(new_modal(&app).focus, NewField::Request);
        for c in "Add rate".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(code(KeyCode::Enter));
        app.handle_paste("limiting\nto login");
        app.handle_key(alt_enter());
        assert!(app.modal.is_none());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::NewRun { project_id, request, target: Target::Pr, skip_review: false, in_place: false, reviewer: crate::factory::RunReviewer::Builtin, approve_findings: false })
                if project_id == "p1" && request == "Add rate\nlimiting\nto login"));
        // Remembered: next time it opens as a builder request with a PR.
        let d = app.new_defaults.get("p1").unwrap();
        assert_eq!(d.kind, crate::model::NewKind::Builder);
        assert_eq!(d.target, Some(Target::Pr));
        // The daemon focuses the new run once it exists.
        app.handle_server(crate::protocol::ServerMsg::FocusRun {
            run_id: "r5eeeeee".into(),
        });
        assert_eq!(app.sel, Some(Sel::Run("r5eeeeee".into())));
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter));
        let m = new_modal(&app);
        assert_eq!(m.kind, crate::model::NewKind::Builder);
        assert_eq!(m.focus, NewField::Request);
        assert_eq!(m.target, Target::Pr);
    }

    #[test]
    fn new_request_in_discovered_repo() {
        let root = std::env::temp_dir().join(format!("mimir-run-root-{}", std::process::id()));
        std::fs::create_dir_all(root.join("freshrepo/.git")).unwrap();
        let mut app = app();
        app.projects_dirs = vec![root.display().to_string()];
        app.handle_key(key('N'));
        app.handle_paste("freshrepo");
        app.handle_key(code(KeyCode::Enter));
        assert!(app.modal.is_none());
        let path = match app.outbox.last() {
            Some(ClientMsg::AddProject { path, .. }) => path.clone(),
            m => panic!("unexpected {m:?}"),
        };
        assert_eq!(path, root.join("freshrepo"));
        // Daemon reports the new project -> the dialog reopens on its form.
        let mut st = app.state.clone();
        st.projects.push(crate::model::Project {
            id: "pnew".into(),
            name: "freshrepo".into(),
            path,
            default_agent: "claude".into(),
        });
        app.handle_server(crate::protocol::ServerMsg::State(st));
        let m = new_modal(&app);
        assert_eq!(m.project_id.as_deref(), Some("pnew"));
        assert!(m.is_git);
        assert_eq!(m.target, Target::LocalMerge); // no remote
    }

    #[test]
    fn new_request_local_merge() {
        let mut app = app();
        open_builder(&mut app);
        assert_eq!(new_modal(&app).base, "main");
        app.handle_key(code(KeyCode::Tab)); // target: local merge (no remote)
        app.handle_key(code(KeyCode::Tab)); // review
        app.handle_key(code(KeyCode::Tab)); // reviewer
        app.handle_key(code(KeyCode::Tab)); // follow-ups
        app.handle_key(code(KeyCode::Tab)); // request
        app.handle_paste("Fix the\nlogin");
        app.handle_key(alt_enter());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::NewRun { request, target: Target::LocalMerge, skip_review: false, .. })
                if request == "Fix the\nlogin"));
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("ends in a local merge"))
        );
    }

    #[test]
    fn new_request_skip_review() {
        let mut app = app();
        open_builder(&mut app);
        app.handle_key(code(KeyCode::Down)); // target
        app.handle_key(code(KeyCode::Down)); // review
        app.handle_key(key(' ')); // skip
        assert!(new_modal(&app).skip_review);
        app.handle_key(code(KeyCode::Down)); // request
        app.handle_paste("Quick fix");
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.modal.is_none());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::NewRun { request, skip_review: true, .. }) if request == "Quick fix"));
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.text.ends_with("; review skipped"))
        );
    }

    /// A real git repository on `branch` (the fake test project has no checked-out branch).
    fn real_repo(tag: &str, branch: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mimir-inplace-{tag}-{}", std::process::id()));
        let repo = dir.join("shop");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q", "-b", branch]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        repo
    }

    #[test]
    fn new_request_in_place() {
        use super::super::NewField;
        let mut app = app();
        app.state.projects[0].path = real_repo("flow", "dev");
        open_builder(&mut app);
        let m = new_modal(&app);
        assert_eq!(m.checked_out.as_deref(), Some("dev"));
        assert!(!m.in_place(), "a worktree is the default");
        app.handle_key(code(KeyCode::Down)); // workspace
        assert_eq!(new_modal(&app).focus, NewField::Workspace);
        app.handle_key(code(KeyCode::Right)); // in place
        // The target row is gone: in place always lands as a local commit.
        let m = new_modal(&app);
        assert!(m.in_place());
        assert!(!m.fields().contains(&NewField::Target));
        assert_eq!(m.effective_target(), Target::LocalMerge);
        app.handle_key(code(KeyCode::Down)); // review
        app.handle_key(code(KeyCode::Down)); // reviewer
        app.handle_key(code(KeyCode::Down)); // follow-ups
        app.handle_key(code(KeyCode::Down)); // request
        app.handle_paste("Fix it");
        app.handle_key(alt_enter());
        assert!(app.modal.is_none());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::NewRun { request, target: Target::LocalMerge, skip_review: false, in_place: true, .. })
                if request == "Fix it"));
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("a commit on dev in the project folder")),
            "{:?}",
            app.notice
        );
    }

    #[test]
    fn gate_on_an_in_place_run() {
        let mut app = app();
        let r = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r3cccccc")
            .unwrap();
        r.target = Target::LocalMerge;
        r.in_place = true;
        r.base = "dev".into();
        select(&mut app, "r3cccccc");
        app.run_action(Action::GateDiscard);
        let Some(Modal::Confirm(c)) = &app.modal else {
            panic!("no confirm: {:?}", app.modal)
        };
        assert!(!c.prompt.contains("worktree"), "{}", c.prompt);
    }

    #[test]
    fn gate_on_a_local_merge_run() {
        let mut app = app();
        let r = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r3cccccc")
            .unwrap();
        r.target = Target::LocalMerge;
        r.base = "main".into();
        select(&mut app, "r3cccccc");
        app.handle_key(key('d')); // draft
        assert!(
            app.outbox.is_empty(),
            "draft sends nothing for a local merge"
        );
        assert!(
            app.palette()
                .run_actions
                .iter()
                .all(|(_, a)| *a != Action::GateDraft)
        );
        app.handle_key(alt_enter()); // approve
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::Gate {
                action: GateAction::Approve { .. },
                ..
            })
        ));
    }

    #[test]
    fn focus_target_applies_after_first_state() {
        let cfg = crate::config::Config::default();
        let mut app = App::new(&cfg, vec!["claude".into()]);
        app.set_term_size(120, 40);
        app.set_focus_target("r1-w1".into());
        app.handle_server(crate::protocol::ServerMsg::State(factory_state()));
        assert_eq!(app.sel, Some(Sel::Run("r1aaaaaa".into())));
        assert_eq!(app.attached.as_deref(), Some("r1-w1"));
        app.set_focus_target("rs2".into());
        assert_eq!(app.sel, Some(Sel::Run("r2bbbbbb".into())));
        app.set_focus_target("s3".into());
        assert_eq!(app.sel, Some(Sel::Session("s3".into())));
        app.set_focus_target("r-r3cc".into());
        assert_eq!(app.sel, Some(Sel::Run("r3cccccc".into())));
    }

    #[test]
    fn palette_order_and_filters() {
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        let Some(Modal::Palette(p)) = &app.modal else {
            panic!("palette")
        };
        let sections: Vec<Section> = p.entries.iter().map(|e| e.0).collect();
        let first_action = sections.iter().position(|s| *s != Section::Runs).unwrap();
        assert!(sections[..first_action].iter().all(|s| *s == Section::Runs));
        assert_eq!(
            first_action, 5,
            "all runs: needing you first, finished last"
        );
        assert!(
            matches!(&p.entries[0].2, PaletteItem::Run(id) if id == "r2bbbbbb" || id == "r3cccccc")
        );
        assert!(
            p.entries[..5]
                .iter()
                .any(|e| matches!(&e.2, PaletteItem::Run(id) if id == "r4dddddd"))
        );
        let first_cmd = sections
            .iter()
            .position(|s| *s == Section::Commands)
            .unwrap();
        assert!(
            sections[first_action..first_cmd]
                .iter()
                .all(|s| *s == Section::RunActions)
        );
        assert!(
            sections[first_cmd..]
                .iter()
                .all(|s| *s == Section::Commands)
        );

        // Fuzzy by short id / title / project.
        for c in "metrics".chars() {
            app.handle_key(key(c));
        }
        let Some(Modal::Palette(p)) = &app.modal else {
            panic!()
        };
        assert!(matches!(&p.entries[0].2, PaletteItem::Run(id) if id == "r3cccccc"));

        // `>` shows commands only.
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_key(key('>'));
        let Some(Modal::Palette(p)) = &app.modal else {
            panic!()
        };
        assert!(p.entries.iter().all(|e| e.0 != Section::Runs));
        assert!(!p.entries.is_empty());

        // Tab scopes runs to the current project (shop): r3 (api) disappears.
        app.handle_key(code(KeyCode::Backspace));
        app.handle_key(code(KeyCode::Tab));
        let Some(Modal::Palette(p)) = &app.modal else {
            panic!()
        };
        let runs: Vec<&PaletteItem> = p
            .entries
            .iter()
            .filter(|e| e.0 == Section::Runs)
            .map(|e| &e.2)
            .collect();
        assert_eq!(runs.len(), 3);
        assert!(!runs.contains(&&PaletteItem::Run("r3cccccc".into())));

        // Choosing a run opens it.
        app.handle_key(code(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert!(app.selected_run().is_some());
    }

    #[test]
    fn escalation_choices() {
        let mut app = app();
        let mut st = app.state.clone();
        st.runs[0].blocker = Some(Blocker::Escalation);
        app.handle_server(crate::protocol::ServerMsg::State(st));
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('a'));
        app.handle_key(key('g'));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::Escalation {
                action: EscalationAction::ToGate,
                ..
            })
        ));
    }

    #[test]
    fn extra_round_only_with_blocking_findings() {
        use crate::factory::{Finding, Severity, Stage};
        let mut app = app();
        let mut st = app.state.clone();
        st.runs[0].stage = Stage::Review;
        st.runs[0].review_round = 1;
        st.runs[0].blocker = Some(Blocker::Escalation);
        st.runs[0].reviewer_activity.verdict = true;
        st.runs[0].findings.clear();
        app.handle_server(crate::protocol::ServerMsg::State(st.clone()));
        select(&mut app, "r1aaaaaa");
        // A finished review with nothing blocking: no extra round.
        app.handle_key(key('a'));
        assert!(app.modal.is_some(), "e opened no modal");
        app.handle_key(key('r'));
        assert!(app.modal.is_some());
        assert!(app.outbox.is_empty());
        app.handle_key(code(KeyCode::Esc));
        // With a blocking finding it is offered.
        st.runs[0].findings = vec![Finding {
            id: "f1".into(),
            severity: Severity::Blocking,
            worker: None,
            file: None,
            line: None,
            text: "bug".into(),
            round: 1,
            overridden: false,
            sent: false,
            repeat_of: None,
            level: None,
            muted: false,
        }];
        app.handle_server(crate::protocol::ServerMsg::State(st));
        app.handle_key(key('a'));
        app.handle_key(key('r'));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::Escalation {
                action: EscalationAction::ExtraRound,
                ..
            })
        ));
    }

    #[test]
    fn escalation_choices_after_syna_failure() {
        let mut app = app();
        let mut st = app.state.clone();
        st.runs[0].blocker = Some(Blocker::Escalation);
        st.runs[0].syna.error = Some("syna unreachable".into());
        app.handle_server(crate::protocol::ServerMsg::State(st));
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('a'));
        // Extra round makes no sense here: the modal stays open.
        app.handle_key(key('r'));
        assert!(app.modal.is_some());
        assert!(!matches!(
            app.outbox.last(),
            Some(ClientMsg::Escalation { .. })
        ));
        app.handle_key(key('t'));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::Escalation {
                action: EscalationAction::RetryReview,
                ..
            })
        ));
        app.handle_key(key('a'));
        app.handle_key(key('b'));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::Escalation {
                action: EscalationAction::BuiltinReview,
                ..
            })
        ));
        // Without a syna failure, t / b do nothing.
        let mut st = app.state.clone();
        st.runs[0].syna.error = None;
        app.handle_server(crate::protocol::ServerMsg::State(st));
        app.outbox.clear();
        app.handle_key(key('a'));
        app.handle_key(key('t'));
        assert!(app.outbox.is_empty());
    }

    #[test]
    fn plan_overlay_is_read_only() {
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        let mut st = app.state.clone();
        st.runs[0].tasks = vec![crate::factory::Task {
            id: "t1".into(),
            title: "do it".into(),
            detail: String::new(),
            files: vec![],
            worker: None,
            status: Default::default(),
        }];
        app.handle_server(crate::protocol::ServerMsg::State(st));
        let sent = app.outbox.len();
        app.handle_key(key('P'));
        assert!(matches!(app.modal, Some(Modal::Plan { scroll: 0, .. })));
        app.handle_key(key('j'));
        assert!(matches!(app.modal, Some(Modal::Plan { scroll: 1, .. })));
        app.handle_key(key('q'));
        assert!(app.modal.is_none());
        assert_eq!(app.outbox.len(), sent);
    }

    #[test]
    fn archive_run_asks_then_sends() {
        use crate::factory::Stage;
        let mut app = app();
        // Active run: X asks to abort, not archive.
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('X'));
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        app.handle_key(key('n'));
        assert!(app.outbox.is_empty());
        // Done run: confirm, then ArchiveRun.
        let mut st = app.state.clone();
        st.runs[0].stage = Stage::Done;
        app.handle_server(crate::protocol::ServerMsg::State(st));
        app.handle_key(key('X'));
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        app.handle_key(key('n'));
        assert!(app.outbox.is_empty());
        app.handle_key(key('X'));
        app.handle_key(key('y'));
        assert!(
            matches!(app.outbox.last(), Some(ClientMsg::ArchiveRun { run_id }) if run_id == "r1aaaaaa")
        );
    }

    #[test]
    fn a_never_archives_and_x_aborts_only_active() {
        use crate::factory::Stage;
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        // Active run: `a` without anything pending only notices; X asks to abort.
        app.handle_key(key('a'));
        assert!(app.modal.is_none());
        assert!(app.outbox.is_empty());
        app.handle_key(key('X'));
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        app.handle_key(key('y'));
        assert!(
            matches!(app.outbox.last(), Some(ClientMsg::AbortRun { run_id }) if run_id == "r1aaaaaa")
        );
        app.outbox.clear();
        // Finished run: `a` has nothing to respond to and does not archive.
        let mut st = app.state.clone();
        st.runs[0].stage = Stage::Done;
        app.handle_server(crate::protocol::ServerMsg::State(st));
        app.handle_key(key('a'));
        assert!(app.modal.is_none());
        assert!(
            app.notice
                .as_ref()
                .unwrap()
                .text
                .contains("Nothing is waiting")
        );
        assert!(app.outbox.is_empty());
        // X archives.
        app.handle_key(key('X'));
        app.handle_key(key('y'));
        assert!(
            matches!(app.outbox.last(), Some(ClientMsg::ArchiveRun { run_id }) if run_id == "r1aaaaaa")
        );
        app.outbox.clear();
        // X on a finished run archives instead of aborting.
        app.handle_key(key('X'));
        assert!(matches!(app.modal, Some(Modal::Confirm(_))));
        assert!(app.outbox.is_empty());
        app.handle_key(key('y'));
        assert!(
            app.outbox
                .iter()
                .all(|m| !matches!(m, ClientMsg::AbortRun { .. }))
        );
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::ArchiveRun { .. })
        ));
    }

    #[test]
    fn follow_up_confirm_and_decline() {
        use crate::factory::{PendingPlan, PlannedTask, Stage};
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        // Nothing proposed: no modal.
        app.handle_key(key('a'));
        assert!(app.modal.is_none());
        let mut st = app.state.clone();
        st.runs[0].pending_plan = Some(PendingPlan {
            tasks: vec![PlannedTask {
                title: "fix the crash".into(),
                detail: "null check".into(),
                files: vec!["src/a.rs".into()],
                worker: Some(1),
                model: None,
                effort: None,
            }],
            at: 0,
        });
        app.handle_server(crate::protocol::ServerMsg::State(st.clone()));
        let sent = app.outbox.len();
        app.handle_key(key('a'));
        assert!(matches!(app.modal, Some(Modal::FollowUp { .. })));
        app.handle_key(code(KeyCode::Esc));
        assert!(app.modal.is_none());
        assert_eq!(app.outbox.len(), sent);
        app.handle_key(key('a'));
        app.handle_key(key('a'));
        assert!(app.modal.is_none());
        assert!(
            matches!(app.outbox.last(), Some(ClientMsg::FollowUp { accept: true, run_id }) if run_id == "r1aaaaaa")
        );
        app.handle_key(key('a'));
        app.handle_key(key('n'));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::FollowUp { accept: false, .. })
        ));
        // Also from the gate screen, and listed among the run's palette actions.
        st.runs[0].stage = Stage::Gate;
        st.runs[0].blocker = Some(Blocker::Gate);
        app.handle_server(crate::protocol::ServerMsg::State(st));
        assert_eq!(app.screen(), Screen::Gate);
        assert!(
            app.palette()
                .run_actions
                .iter()
                .any(|(_, a)| *a == Action::RunAnswer)
        );
        app.handle_key(key('a'));
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::FollowUp { accept: true, .. })
        ));
    }

    #[test]
    fn a_picks_between_escalation_and_question() {
        let mut app = app();
        let mut st = app.state.clone();
        st.runs[0].blocker = Some(Blocker::Escalation);
        app.handle_server(crate::protocol::ServerMsg::State(st));
        ask(&mut app, "r1-w1", AskKind::Stopped, &[], 5);
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('a'));
        let Some(Modal::Respond { picker, .. }) = &app.modal else {
            panic!("expected Respond");
        };
        assert_eq!(picker.items.len(), 2);
        assert_eq!(picker.items[0].1, Pending::Escalation);
        assert_eq!(picker.items[1].1, Pending::Question("r1-w1".into()));
        app.handle_key(code(KeyCode::Down));
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(app.modal, Some(Modal::Answer { .. })));
    }

    fn finding(id: &str, text: &str) -> crate::factory::Finding {
        crate::factory::Finding {
            id: id.into(),
            severity: crate::factory::Severity::Blocking,
            worker: None,
            file: Some("src/a.rs".into()),
            line: Some(3),
            text: text.into(),
            round: 1,
            overridden: false,
            sent: false,
            repeat_of: None,
            level: None,
            muted: false,
        }
    }

    #[test]
    fn a_opens_approve_findings_and_sends_skips() {
        let mut app = app();
        let mut st = app.state.clone();
        st.runs[0].stage = crate::factory::Stage::Review;
        st.runs[0].review_round = 1;
        st.runs[0].approve_findings = true;
        st.runs[0].findings = vec![finding("f1", "one"), finding("f2", "two")];
        st.runs[0].blocker = Some(Blocker::Findings);
        app.handle_server(crate::protocol::ServerMsg::State(st));
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('a'));
        let Some(Modal::ApproveFindings { items, .. }) = &app.modal else {
            panic!("expected ApproveFindings, got {:?}", app.modal);
        };
        assert_eq!(
            items,
            &vec![("f1".to_string(), true), ("f2".to_string(), true)]
        );
        app.handle_key(code(KeyCode::Down));
        app.handle_key(key(' '));
        app.handle_key(code(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::ApproveFindings { run_id, skip }) if run_id == "r1aaaaaa" && skip == &vec!["f2".to_string()]));
        // `s` skips all, Esc sends nothing.
        app.handle_key(key('a'));
        app.handle_key(key('s'));
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::ApproveFindings { skip, .. }) if skip.len() == 2));
        app.outbox.clear();
        app.handle_key(key('a'));
        app.handle_key(code(KeyCode::Esc));
        assert!(app.modal.is_none() && app.outbox.is_empty());
    }

    #[test]
    fn approve_findings_full_view() {
        let mut app = app();
        let mut st = app.state.clone();
        st.runs[0].stage = crate::factory::Stage::Review;
        st.runs[0].review_round = 1;
        st.runs[0].approve_findings = true;
        st.runs[0].findings = vec![finding("f1", "one"), finding("f2", "two")];
        st.runs[0].blocker = Some(Blocker::Findings);
        app.handle_server(crate::protocol::ServerMsg::State(st));
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('a'));
        let state = |app: &App| match &app.modal {
            Some(Modal::ApproveFindings {
                items,
                cursor,
                detail,
                ..
            }) => (items.clone(), *cursor, *detail),
            m => panic!("expected ApproveFindings, got {m:?}"),
        };
        // v opens the full view; scrolling never goes below 0.
        app.handle_key(key('v'));
        assert_eq!(state(&app).2, Some(0));
        app.handle_key(key('j'));
        assert_eq!(state(&app).2, Some(1));
        app.handle_key(key('k'));
        app.handle_key(key('k'));
        assert_eq!(state(&app).2, Some(0));
        // Esc goes back to the list, the modal stays open and nothing was sent.
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(state(&app).2, None);
        assert!(app.outbox.is_empty());
        // n moves to the next finding, space toggles it from the full view.
        app.handle_key(code(KeyCode::Tab));
        app.handle_key(key('n'));
        let (items, cursor, detail) = state(&app);
        assert_eq!((cursor, detail), (1, Some(0)));
        assert!(items.iter().all(|i| i.1));
        app.handle_key(key(' '));
        assert!(!state(&app).0[1].1);
        app.handle_key(key('p'));
        assert_eq!(state(&app).1, 0);
        app.handle_key(key('n'));
        // Enter from the full view sends with the right skip list.
        app.handle_key(code(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert!(matches!(app.outbox.last(),
            Some(ClientMsg::ApproveFindings { run_id, skip }) if run_id == "r1aaaaaa" && skip == &vec!["f2".to_string()]));
    }

    #[test]
    fn run_options_toggle_follow_up_approval() {
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        let r = app.state.run("r1aaaaaa").unwrap().clone();
        let picker = run_options_picker(&r);
        assert!(
            picker
                .items
                .iter()
                .any(|i| i.1 == RunOption::ApproveFindings(true))
        );
        app.modal = Some(Modal::RunOptions {
            run_id: "r1aaaaaa".into(),
            picker,
        });
        loop {
            let Some(Modal::RunOptions { picker, .. }) = &app.modal else {
                panic!()
            };
            if matches!(picker.selected(), Some(RunOption::ApproveFindings(_))) {
                break;
            }
            app.handle_key(code(KeyCode::Down));
        }
        app.handle_key(code(KeyCode::Enter));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::SetRunOptions {
                skip_review: None,
                target: None,
                approve_findings: Some(true),
                ..
            })
        ));
    }

    #[test]
    fn a_opens_follow_up_when_only_that_is_pending() {
        use crate::factory::PendingPlan;
        let mut app = app();
        let mut st = app.state.clone();
        st.runs[0].pending_plan = Some(PendingPlan {
            tasks: vec![],
            at: 0,
        });
        app.handle_server(crate::protocol::ServerMsg::State(st));
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('a'));
        assert!(matches!(app.modal, Some(Modal::FollowUp { .. })));
    }

    #[test]
    fn log_focus_scrolls() {
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        // l alone no longer grabs the keys; L focuses the log.
        app.handle_key(key('l'));
        assert!(!app.run_ui.as_ref().unwrap().log_focus);
        app.handle_key(key('L'));
        assert!(app.run_ui.as_ref().unwrap().log_focus);
        app.handle_key(key('k'));
        assert_eq!(app.run_ui.as_ref().unwrap().log_scroll, 1);
        // j/k don't move the sidebar while the log has focus.
        assert_eq!(app.sel, Some(Sel::Run("r1aaaaaa".into())));
        app.handle_key(code(KeyCode::Esc));
        assert!(!app.run_ui.as_ref().unwrap().log_focus);
        assert_eq!(app.screen(), Screen::Run);
        // The leader also leaves the log; j then moves the sidebar again.
        app.handle_key(key('L'));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        assert!(!app.run_ui.as_ref().unwrap().log_focus);
        app.handle_key(code(KeyCode::Esc)); // out of the page, which l moved into
        app.handle_key(key('j'));
        assert_ne!(app.sel, Some(Sel::Run("r1aaaaaa".into())));
    }

    #[test]
    fn run_options_turn_review_off_and_change_plan() {
        let mut app = app();
        select(&mut app, "r1aaaaaa");
        app.handle_key(key('S'));
        assert!(matches!(app.modal, Some(Modal::RunOptions { .. })));
        // Cursor starts on the current merge plan; move up to the review item and choose it.
        for _ in 0..3 {
            let Some(Modal::RunOptions { picker, .. }) = &app.modal else {
                panic!("no picker");
            };
            if matches!(picker.selected(), Some(RunOption::SkipReview(_))) {
                break;
            }
            app.handle_key(code(KeyCode::Up));
        }
        app.handle_key(code(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::SetRunOptions {
                skip_review: Some(true),
                target: None,
                ..
            })
        ));
        // In-place runs only offer the review toggle.
        let mut st = app.state.clone();
        st.runs[0].in_place = true;
        app.handle_server(crate::protocol::ServerMsg::State(st));
        app.handle_key(key('S'));
        let Some(Modal::RunOptions { picker, .. }) = &app.modal else {
            panic!("no picker");
        };
        assert_eq!(picker.items.len(), 2, "review toggle + follow-up approval");
    }
}
