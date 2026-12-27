//! Hub sessions on the client: the overview's focus and keys, attaching to its agents, the
//! confirms, and the read-only view of a built-in subagent. No I/O, like the rest of `app`.

use super::factory::scroll_up_key;
use super::*;
use mimir_core::hub::{Hub, SubagentState};

/// Ask for more of a subagent's transcript at most this often.
const SUBAGENT_POLL: Duration = Duration::from_secs(1);
/// …and wait this long after an error.
const SUBAGENT_RETRY: Duration = Duration::from_secs(10);

/// A card on the overview. Focus is kept by id, so a card that moves keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum HubFocus {
    #[default]
    Orchestrator,
    Child(Id),
    Subagent(String),
}

/// A move across the cards as they are laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dir {
    Left,
    Right,
    Up,
    Down,
}

/// Where a move from card `i` of `n` ends up. The first `n_live` cards form a grid of
/// `cols` columns (one for the list); the finished ones are lines below it. No wrap-around.
fn grid_step(i: usize, n: usize, n_live: usize, cols: usize, dir: Dir) -> usize {
    let cols = cols.max(1);
    let live = i < n_live;
    match dir {
        Dir::Left if live && !i.is_multiple_of(cols) => i - 1,
        Dir::Right if live && i % cols + 1 < cols && i + 1 < n_live => i + 1,
        Dir::Down if live && i + cols < n_live => i + cols,
        // A shorter last row is entered at its end.
        Dir::Down if live && i / cols < (n_live - 1) / cols => n_live - 1,
        // From the last row to the first finished one, then down those.
        Dir::Down if live && n_live < n => n_live,
        Dir::Down if !live && i + 1 < n => i + 1,
        Dir::Up if live && i >= cols => i - cols,
        Dir::Up if !live => i.saturating_sub(1),
        _ => i,
    }
}

/// Overview state of one hub (kept while the client runs).
#[derive(Clone, Debug, Default)]
pub struct HubUi {
    pub focus: HubFocus,
    /// Log lines scrolled up from the newest.
    pub log_scroll: usize,
    /// The log fills the screen and takes the scroll keys.
    pub show_log: bool,
}

/// The number of cards that are not finished: they come first in [`cards`].
pub fn live_cards(h: &Hub) -> usize {
    let running = h
        .subagents
        .iter()
        .filter(|a| a.state == SubagentState::Running)
        .count();
    1 + h.open_children().count() + running
}

/// The overview's cards in order: the orchestrator, open children, running subagents, then
/// the finished ones, newest first.
pub fn cards(h: &Hub) -> Vec<HubFocus> {
    let mut v = vec![HubFocus::Orchestrator];
    v.extend(h.open_children().map(|c| HubFocus::Child(c.id.clone())));
    let mut done: Vec<(u64, HubFocus)> = h
        .children
        .iter()
        .filter_map(|c| c.closed_at.map(|at| (at, HubFocus::Child(c.id.clone()))))
        .collect();
    for a in &h.subagents {
        let f = HubFocus::Subagent(a.id.clone());
        match a.state {
            SubagentState::Running => v.push(f),
            _ => done.push((a.last_at, f)),
        }
    }
    done.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    v.extend(done.into_iter().map(|(_, f)| f));
    v
}

pub(super) fn subagents_running(s: &Session) -> bool {
    !s.archived
        && s.hub.as_ref().is_some_and(|h| {
            h.subagents
                .iter()
                .any(|a| a.state == SubagentState::Running)
        })
}

/// A read-only scrolling text that follows its end until scrolled up.
#[derive(Clone, Debug)]
pub struct AgentView {
    pub title: String,
    lines: Vec<String>,
    /// `lines` wrapped to the view's width, each with its line's first character (the kind
    /// of line: `>` prompt, `·` tool call, `✕` failed result).
    pub rows: Vec<(char, String)>,
    /// Rows scrolled up from the end (0 = following it).
    pub up: usize,
    /// Inner width and height of the view.
    size: (usize, usize),
    /// The subagent it reads; None for a fixed text (a closed child's result).
    source: Option<SubagentSource>,
}

/// Outer size of the view's popup on a terminal of this size.
pub fn agent_view_size((cols, rows): (u16, u16)) -> (u16, u16) {
    (cols.saturating_sub(6).min(140), rows.saturating_sub(4))
}

/// Where an [`AgentView`] gets its lines, and how far it has read.
#[derive(Clone, Debug)]
struct SubagentSource {
    session_id: Id,
    agent_id: String,
    offset: u64,
    /// A request is outstanding.
    waiting: bool,
    next_ask: Option<Instant>,
    /// The subagent was running when the last request was sent.
    asked_running: bool,
    /// It has ended and everything it wrote has been read.
    complete: bool,
}

impl AgentView {
    fn new(title: String, term_size: (u16, u16), source: Option<SubagentSource>) -> AgentView {
        let mut v = AgentView {
            title,
            lines: vec![],
            rows: vec![],
            up: 0,
            size: (1, 1),
            source,
        };
        v.resize(term_size);
        v
    }

    /// Rows it can be scrolled up: the first one ends up on top.
    fn max_up(&self) -> usize {
        self.rows.len().saturating_sub(self.size.1)
    }

    fn append(&mut self, lines: Vec<String>) {
        for l in lines {
            let kind = l.chars().next().unwrap_or(' ');
            // Wrapped rows keep their line's indent.
            let indent: String = l.chars().take_while(|c| *c == ' ').collect();
            let indent = if indent.len() * 2 > self.size.0 {
                String::new()
            } else {
                indent
            };
            let rows = crate::ui::run::wrap_text(&l, self.size.0 - indent.len());
            if self.up > 0 {
                // Scrolled up: keep the same rows in view.
                self.up += rows.len().max(1);
            }
            if rows.is_empty() {
                self.rows.push((kind, String::new()));
            }
            self.rows
                .extend(rows.into_iter().map(|r| (kind, format!("{indent}{r}"))));
            self.lines.push(l);
        }
    }

    pub(super) fn resize(&mut self, term_size: (u16, u16)) {
        let (w, h) = agent_view_size(term_size);
        let size = (
            (w.saturating_sub(2) as usize).max(1),
            (h.saturating_sub(2) as usize).max(1),
        );
        if size != self.size {
            self.size = size;
            let (up, lines) = (self.up, std::mem::take(&mut self.lines));
            self.rows.clear();
            self.up = 0;
            self.append(lines);
            self.up = up.min(self.max_up());
        }
    }

    /// Still waiting for the first lines.
    pub fn loading(&self) -> bool {
        self.rows.is_empty() && self.source.as_ref().is_some_and(|s| !s.complete)
    }

    pub(super) fn key(mut self, ev: &KeyEvent) -> Option<AgentView> {
        let max = self.max_up();
        match ev.code {
            KeyCode::Esc | KeyCode::Char('q') => return None,
            KeyCode::Char(' ') => self.up = self.up.saturating_sub(10),
            KeyCode::Home => self.up = max,
            KeyCode::End => self.up = 0,
            _ => {
                scroll_up_key(ev, &mut self.up, max + 1);
            }
        }
        Some(self)
    }
}

impl App {
    /// The overview state of a hub (defaults until it is used).
    pub fn hub_ui_for(&self, session_id: &str) -> HubUi {
        self.hub_ui.get(session_id).cloned().unwrap_or_default()
    }

    /// The focused card; the orchestrator when the focused one is gone.
    pub fn hub_focus(&self, session_id: &str, h: &Hub) -> HubFocus {
        let f = self.hub_ui_for(session_id).focus;
        let gone = match &f {
            HubFocus::Orchestrator => false,
            HubFocus::Child(id) => h.children.iter().all(|c| &c.id != id),
            HubFocus::Subagent(id) => h.subagents.iter().all(|a| &a.id != id),
        };
        if gone { HubFocus::Orchestrator } else { f }
    }

    /// Scroll keys while the log is shown.
    pub(super) fn hub_log_key(&mut self, ev: &KeyEvent) -> bool {
        let Some(s) = self.selected_hub() else {
            return false;
        };
        let (id, n) = (s.id.clone(), s.hub.as_ref().map_or(0, |h| h.log.len()));
        let Some(ui) = self.hub_ui.get_mut(&id).filter(|u| u.show_log) else {
            return false;
        };
        if ev.code == KeyCode::Esc {
            ui.show_log = false;
            ui.log_scroll = 0;
            return true;
        }
        scroll_up_key(ev, &mut ui.log_scroll, n)
    }

    pub(super) fn hub_action(&mut self, a: Action) {
        let Some(s) = self.selected_hub().cloned() else {
            return self.notice("No hub selected");
        };
        let Some(h) = &s.hub else { return };
        let focus = self.hub_focus(&s.id, h);
        match a {
            Action::HubOpen => self.open_hub_card(&s, h, &focus),
            Action::HubOrchestrator => self.open_hub_card(&s, h, &HubFocus::Orchestrator),
            Action::HubCard(n) => match cards(h).into_iter().nth(n as usize - 1) {
                Some(f) => {
                    self.focus_page();
                    if f == focus {
                        self.open_hub_card(&s, h, &f);
                    } else {
                        self.focus_hub_card(&s.id, f);
                    }
                }
                None => self.notice(format!("No card {n}")),
            },
            // Never enters the page: the sidebar is already the leftmost place. With
            // nothing further left it goes back there, as the leader does.
            Action::HubLeft => {
                if self.page_focused()
                    && !self.hub_ui_for(&s.id).show_log
                    && !self.hub_move(Dir::Left)
                {
                    self.page_focus = None;
                }
            }
            // From the sidebar it only enters the page, on the card already selected.
            Action::HubRight => {
                if self.page_focused() {
                    self.hub_move(Dir::Right);
                } else {
                    self.focus_page();
                }
            }
            Action::HubNext | Action::HubPrev => {
                self.focus_page();
                let v = cards(h);
                let (i, n) = (v.iter().position(|f| *f == focus).unwrap_or(0), v.len());
                let next = if a == Action::HubNext {
                    i + 1
                } else {
                    i + n - 1
                };
                self.focus_hub_card(&s.id, v[next % n].clone());
            }
            Action::HubCloseChild => {
                let child = match &focus {
                    HubFocus::Child(id) => h.children.iter().find(|c| &c.id == id),
                    HubFocus::Orchestrator => {
                        return self
                            .notice("The orchestrator stays; focus a child to close, or archive");
                    }
                    HubFocus::Subagent(_) => {
                        return self
                            .notice("Built-in subagents are read-only; they end themselves");
                    }
                };
                let Some(c) = child.filter(|c| c.closed_at.is_none()) else {
                    return self.notice("That child is closed already");
                };
                let stays = match &c.worktree {
                    Some(w) => format!("its worktree ({}) stays", w.branch),
                    None => "the files it changed stay".to_string(),
                };
                self.modal = Some(Modal::Confirm(Confirm {
                    prompt: format!("Close \"{}\"? Its agent stops; {stays}. [y/N]", c.name),
                    yes: ConfirmAction::CloseChild {
                        session_id: s.id.clone(),
                        child_id: c.id.clone(),
                    },
                    no: None,
                    default_yes: false,
                }));
            }
            Action::HubLog => {
                let ui = self.hub_ui.entry(s.id.clone()).or_default();
                ui.show_log = !ui.show_log;
                ui.log_scroll = 0;
            }
            Action::HubDiff => self.hub_diff(&s, h, &focus),
            Action::HubArchive => self.run_action(Action::Archive),
            _ => {}
        }
    }

    /// Move the card focus the way the cards are laid out on screen. False when there is
    /// nothing that way.
    pub(super) fn hub_move(&mut self, dir: Dir) -> bool {
        let Some(s) = self.selected_hub() else {
            return false;
        };
        let Some(h) = &s.hub else { return false };
        let v = cards(h);
        let focus = self.hub_focus(&s.id, h);
        let i = v.iter().position(|f| *f == focus).unwrap_or(0);
        let cols = crate::ui::hub::grid_columns(self, s, h);
        let next = grid_step(i, v.len(), live_cards(h), cols, dir);
        let (id, f) = (s.id.clone(), v[next].clone());
        self.focus_hub_card(&id, f);
        next != i
    }

    fn focus_hub_card(&mut self, session_id: &str, f: HubFocus) {
        self.hub_ui.entry(session_id.to_string()).or_default().focus = f;
    }

    /// Attach to a card's pane, or show what a card without one has to read.
    fn open_hub_card(&mut self, s: &Session, h: &Hub, f: &HubFocus) {
        self.focus_hub_card(&s.id, f.clone());
        match f {
            HubFocus::Orchestrator => {
                self.attach_run_pane(Some(h.orchestrator_pane.clone()), "orchestrator")
            }
            HubFocus::Child(id) => {
                let Some(c) = h.children.iter().find(|c| &c.id == id) else {
                    return;
                };
                if c.closed_at.is_none() {
                    return self.attach_run_pane(Some(c.pane_id.clone()), &c.name);
                }
                let mut lines = vec!["Task".to_string()];
                lines.extend(c.task.lines().map(|l| format!("  {l}")));
                lines.extend([String::new(), "Result".to_string()]);
                if c.result.trim().is_empty() {
                    lines.push("  (none reported)".into());
                }
                lines.extend(c.result.lines().map(|l| format!("  {l}")));
                let mut v = AgentView::new(format!("{} · closed", c.name), self.term_size, None);
                v.append(lines);
                v.up = v.max_up();
                self.modal = Some(Modal::AgentView(v));
            }
            HubFocus::Subagent(id) => {
                let Some(a) = h.subagents.iter().find(|a| &a.id == id) else {
                    return;
                };
                let name = if a.description.is_empty() {
                    &a.agent_type
                } else {
                    &a.description
                };
                let source = SubagentSource {
                    session_id: s.id.clone(),
                    agent_id: a.id.clone(),
                    offset: 0,
                    waiting: false,
                    next_ask: None,
                    asked_running: true,
                    complete: false,
                };
                self.modal = Some(Modal::AgentView(AgentView::new(
                    format!("{name} · built-in, read-only"),
                    self.term_size,
                    Some(source),
                )));
                self.poll_subagent(Instant::now());
            }
        }
    }

    /// The diff of the focused agent's folder: a child's own, else the session's.
    fn hub_diff(&mut self, s: &Session, h: &Hub, f: &HubFocus) {
        let child = match f {
            HubFocus::Child(id) => h.children.iter().find(|c| &c.id == id),
            _ => None,
        };
        let pane_dir = |pane: &str| {
            let p = s.panes.iter().find(|p| p.id == pane)?;
            Some(p.cwd.clone())
        };
        let (dir, name) = match child {
            Some(c) => (
                c.worktree
                    .as_ref()
                    .map(|w| w.path.clone())
                    .or_else(|| pane_dir(&c.pane_id)),
                c.name.clone(),
            ),
            None => (None, s.title.clone()),
        };
        let dir = dir.or_else(|| self.state.project(&s.project_id).map(|p| s.cwd(p)));
        match dir {
            Some(d) => self.show_diff_in(&d, name),
            None => self.notice("No folder for this session"),
        }
    }

    /// Ask before turning the active pane's session into a hub.
    pub(super) fn confirm_make_hub(&mut self) {
        if self.selected_run().is_some() {
            return self.notice("A builder run's session can't become a hub");
        }
        let Some(s) = self.selected_session() else {
            return self.notice("No session selected");
        };
        if s.hub.is_some() {
            return self.notice("This session is a hub already");
        }
        if s.archived {
            return self.notice("Unarchive the session first");
        }
        let Some(p) = self.active_pane() else {
            return self.notice("This session has no agent pane");
        };
        match &p.kind {
            PaneKind::Agent { agent, .. } if agent == "claude" => {}
            PaneKind::Agent { .. } => return self.notice("A hub needs the claude agent"),
            _ => return self.notice("Switch to the agent's pane first; a shell can't be a hub"),
        }
        self.modal = Some(Modal::Confirm(Confirm {
            prompt: format!(
                "Turn \"{}\" into a hub? The agent restarts and resumes this conversation. [y/N]",
                s.title
            ),
            yes: ConfirmAction::MakeHub {
                session_id: s.id.clone(),
                pane_id: p.id.clone(),
            },
            no: None,
            default_yes: false,
        }));
    }

    // ---- subagent view ----

    /// Ask for the next part of the shown subagent's transcript when it is time to.
    pub(super) fn poll_subagent(&mut self, now: Instant) {
        let Some(Modal::AgentView(AgentView {
            source: Some(src), ..
        })) = &mut self.modal
        else {
            return;
        };
        if src.waiting || src.next_ask.is_some_and(|t| now < t) {
            return;
        }
        let running = self
            .state
            .session(&src.session_id)
            .and_then(|s| s.hub.as_ref())
            .and_then(|h| h.subagents.iter().find(|a| a.id == src.agent_id))
            .is_some_and(|a| a.state == SubagentState::Running);
        if src.complete && !running {
            return;
        }
        src.waiting = true;
        src.asked_running = running;
        src.next_ask = Some(now + SUBAGENT_POLL);
        self.outbox.push(ClientMsg::ReadSubagent {
            session_id: src.session_id.clone(),
            agent_id: src.agent_id.clone(),
            offset: src.offset,
        });
    }

    /// More of a transcript. Late replies (another subagent, an old offset) are ignored.
    pub(super) fn on_subagent_text(
        &mut self,
        session_id: &str,
        agent_id: &str,
        from: u64,
        offset: u64,
        lines: Vec<String>,
    ) {
        let Some(Modal::AgentView(v)) = &mut self.modal else {
            return;
        };
        let Some(src) = v.source.as_mut().filter(|s| {
            s.waiting && s.session_id == session_id && s.agent_id == agent_id && s.offset == from
        }) else {
            return;
        };
        src.waiting = false;
        src.complete = offset == from && !src.asked_running;
        src.offset = offset;
        v.append(lines);
    }

    /// The daemon reported an error: let the subagent view ask again, but not at once.
    pub(super) fn subagent_error(&mut self) {
        if let Some(Modal::AgentView(AgentView {
            source: Some(src), ..
        })) = &mut self.modal
            && src.waiting
        {
            src.waiting = false;
            src.next_ask = Some(Instant::now() + SUBAGENT_RETRY);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::super::tests::app_with;
    use super::*;
    use crate::sidebar::tests::{fake_state, session};
    use mimir_core::hub::{HubChild, HubMessage, HubThread, Subagent, ThreadState};
    use mimir_core::usage::{ModelTokens, TokenTotals};

    fn tokens(input: u64, output: u64) -> TokenTotals {
        let m = ModelTokens {
            input,
            output,
            cache_read: input * 9,
            turns: 4,
            ..Default::default()
        };
        TokenTotals {
            input,
            output,
            cache_read: input * 9,
            turns: 4,
            models: [("claude-opus-5".to_string(), m)].into(),
            ..Default::default()
        }
    }

    pub fn subagent(i: u64, state: SubagentState, now: u64) -> Subagent {
        Subagent {
            id: format!("a{i}"),
            pane_id: "h1-p1".into(),
            description: format!("Look into module {i}"),
            agent_type: "Explore".into(),
            model: Some("haiku".into()),
            state,
            doing: format!("Read src/m{i}.rs"),
            tokens: tokens(1_000, 200),
            started_at: now - 600 - i,
            last_at: now - 300 + i,
            ..Default::default()
        }
    }

    /// `fake_state` with hub `h1` selected: an orchestrator, two open children (one with
    /// its own worktree, one that has reported), a closed one and `subagents`.
    pub fn hub_state(subagents: Vec<Subagent>) -> AppState {
        let now = crate::model::now_secs();
        let mut st = fake_state();
        let mut s = session("h1", "p1", "kb frontend", Status::Working);
        s.created_at = now - 7_500;
        for (id, status) in [("h1-c1", Status::Working), ("h1-c2", Status::Idle)] {
            let mut p = s.panes[0].clone();
            p.id = id.into();
            p.status = status;
            p.tokens.insert("t".into(), tokens(2_000, 5_000));
            p.context_tokens = Some(48_000);
            s.panes.push(p);
        }
        s.panes[0].tokens.insert("t".into(), tokens(9_000, 21_000));
        s.panes[0].context_tokens = Some(112_000);
        let child = |id: &str, name: &str, pane: &str| HubChild {
            id: id.into(),
            name: name.into(),
            pane_id: pane.into(),
            task: format!("Work on {name}\n- first\n- second"),
            started_at: now - 400,
            pending: true,
            ..Default::default()
        };
        let mut h = Hub::new("h1-p1".into());
        h.doing = "$ mimir hub list".into();
        h.doing_at = now - 2;
        h.summary = "Migrating the editor; search is waiting on a decision.".into();
        h.status_at = now - 130;
        h.threads = vec![
            HubThread {
                text: "Which search backend?".into(),
                state: ThreadState::Waiting,
            },
            HubThread {
                text: "Editor migration".into(),
                state: ThreadState::Open,
            },
            HubThread {
                text: "Upgrade React".into(),
                state: ThreadState::Done,
            },
        ];
        h.children = vec![
            HubChild {
                worktree: Some(crate::model::Worktree {
                    path: "/wt/editor".into(),
                    branch: "mimir/editor-port".into(),
                    created_branch: true,
                }),
                model: Some("opus".into()),
                effort: Some("high".into()),
                doing: "Edit src/editor.tsx".into(),
                doing_at: now - 1,
                ..child("c1", "editor", "h1-c1")
            },
            HubChild {
                pending: false,
                result: "Two backends fit;\nMeilisearch is simpler".into(),
                finished_at: Some(now - 60),
                ..child("c2", "search-research", "h1-c2")
            },
            HubChild {
                pending: false,
                result: "React 19 is in".into(),
                finished_at: Some(now - 2_000),
                closed_at: Some(now - 1_900),
                started_at: now - 3_000,
                tokens: tokens(500, 900),
                ..child("c3", "react-upgrade", "h1-c3")
            },
        ];
        h.subagents = subagents;
        h.log("you", "turned this session into a hub", now - 7_400);
        h.log("orchestrator", "started editor", now - 400);
        h.log("search-research", "Two backends fit", now - 60);
        h.inbox = vec![HubMessage {
            to_pane: "h1-p1".into(),
            from: "search-research".into(),
            text: "Two backends fit".into(),
            at: now - 60,
        }];
        for i in 0..20u64 {
            h.token_history.push(crate::factory::TokenSample {
                at: now - 2_000 + i * 100,
                total: i * i * 900,
                output: i * i * 60,
            });
        }
        s.hub = Some(h);
        st.sessions.push(s);
        st.ui.selected_session = Some("h1".into());
        st
    }

    fn hub_app() -> App {
        let now = crate::model::now_secs();
        app_with(hub_state(vec![
            subagent(1, SubagentState::Running, now),
            subagent(2, SubagentState::Finished, now),
        ]))
    }

    fn key(c: char) -> KeyEvent {
        code(KeyCode::Char(c))
    }
    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn hub_of(app: &App) -> &Hub {
        app.state.session("h1").unwrap().hub.as_ref().unwrap()
    }
    fn focus(app: &App) -> HubFocus {
        app.hub_focus("h1", hub_of(app))
    }
    fn update(app: &mut App, f: impl FnOnce(&mut Session)) {
        let mut st = app.state.clone();
        f(st.sessions.iter_mut().find(|s| s.id == "h1").unwrap());
        app.handle_server(ServerMsg::State(st));
    }
    fn child(id: &str) -> HubFocus {
        HubFocus::Child(id.into())
    }
    /// The only message queued for the daemon.
    #[track_caller]
    fn sent(app: &App, want: ClientMsg) {
        assert_eq!(format!("{:?}", app.outbox), format!("{:?}", [want]));
    }
    fn notice(app: &App) -> &str {
        app.notice.as_ref().map_or("", |n| n.text.as_str())
    }

    #[test]
    fn overview_attaches_nothing_and_back_returns_to_it() {
        let mut app = hub_app();
        assert_eq!(app.screen(), Screen::Hub);
        assert!(app.active_pane().is_none() && app.attached.is_none());
        // Typing reaches no pane.
        app.handle_key(key('i'));
        app.handle_paste("hello");
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.outbox.is_empty(), "{:?}", app.outbox);

        // Enter opens the orchestrator; esc comes back and stops watching it.
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Pane);
        assert_eq!(app.attached.as_deref(), Some("h1-p1"));
        assert!(notice(&app).contains("back to the hub"));
        assert!(crate::ui::footer_hint(&app).contains("back to the hub"));
        app.outbox.clear();
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.screen(), Screen::Hub);
        assert!(app.attached.is_none());
        sent(&app, ClientMsg::Detach);

        // From insert mode the leader leaves the pane in two steps.
        app.handle_key(key('O'));
        app.handle_key(key('i'));
        assert_eq!(app.mode, Mode::Insert);
        let leader = KeyEvent::new(app.leader.code, app.leader.mods);
        app.handle_key(leader);
        app.handle_key(leader);
        assert_eq!(app.screen(), Screen::Hub);

        // Panes are switched like a run's.
        app.handle_key(key('O'));
        app.handle_key(key('2'));
        assert_eq!(app.attached.as_deref(), Some("h1-c1"));
        // Leaving for another session and coming back shows the overview first.
        app.select_session("s1");
        assert_eq!(
            app.screen(),
            Screen::Pane,
            "normal sessions show their pane"
        );
        assert_eq!(app.attached.as_deref(), Some("s1-p1"));
        app.select_session("h1");
        assert_eq!(app.screen(), Screen::Hub);
        // Selected through "Recent" too.
        app.set_sel(Sel::Recent(RecentRef::Session("h1".into())));
        assert_eq!(app.screen(), Screen::Hub);
        // A daemon focus request doesn't start typing anywhere.
        app.handle_key(key('O'));
        app.handle_server(ServerMsg::Focus {
            session_id: "h1".into(),
        });
        assert_eq!((app.screen(), app.mode), (Screen::Hub, Mode::Normal));
    }

    #[test]
    fn a_lost_pane_falls_back_to_the_overview() {
        let mut app = hub_app();
        app.handle_key(key('2'));
        assert_eq!((app.screen(), focus(&app)), (Screen::Hub, child("c1")));
        app.handle_key(key('2'));
        assert_eq!(app.attached.as_deref(), Some("h1-c1"));
        app.handle_key(key('i'));
        update(&mut app, |s| s.panes.retain(|p| p.id != "h1-c1"));
        assert_eq!((app.screen(), app.mode), (Screen::Hub, Mode::Normal));
        assert!(app.attached.is_none());
        // Its card is still there; the pane is not.
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Hub);
        assert!(notice(&app).contains("not running"));
    }

    #[test]
    fn focus_target_and_new_panes_open_in_the_hub() {
        let mut app = hub_app();
        app.set_focus_target("h1-c2".into());
        assert_eq!(app.attached.as_deref(), Some("h1-c2"));
        // A shell added from there is shown, and esc still leads to the overview.
        app.handle_key(key('t'));
        app.handle_key(code(KeyCode::Enter));
        update(&mut app, |s| {
            let mut p = s.panes[0].clone();
            p.id = "h1-sh".into();
            p.kind = PaneKind::Shell;
            s.panes.push(p);
        });
        assert_eq!(app.attached.as_deref(), Some("h1-sh"));
        app.handle_key(key('H'));
        assert!(notice(&app).contains("hub already"));
        app.handle_key(code(KeyCode::Esc));
        assert_eq!(app.screen(), Screen::Hub);
    }

    #[test]
    fn cards_are_ordered_and_focus_is_kept_by_id() {
        let mut app = hub_app();
        let sub = |id: &str| HubFocus::Subagent(id.into());
        assert_eq!(
            cards(hub_of(&app)),
            [
                HubFocus::Orchestrator,
                child("c1"),
                child("c2"),
                sub("a1"),
                sub("a2"),
                child("c3"),
            ]
        );
        app.handle_key(code(KeyCode::BackTab));
        assert_eq!(focus(&app), child("c3"));
        app.handle_key(code(KeyCode::Tab));
        app.handle_key(code(KeyCode::Tab));
        app.handle_key(code(KeyCode::Tab));
        assert_eq!(focus(&app), child("c2"));
        // The first child closes: c2 moves up one card and keeps the focus.
        update(&mut app, |s| {
            s.hub.as_mut().unwrap().children[0].closed_at = Some(crate::model::now_secs())
        });
        assert_eq!(focus(&app), child("c2"));
        app.handle_key(key('x'));
        let Some(Modal::Confirm(c)) = &app.modal else {
            panic!("confirm")
        };
        assert!(c.prompt.contains("search-research"), "{}", c.prompt);
        app.handle_key(code(KeyCode::Esc));
        // The focused card is gone altogether: the orchestrator.
        update(&mut app, |s| {
            s.hub.as_mut().unwrap().children.retain(|c| c.id != "c2")
        });
        assert_eq!(focus(&app), HubFocus::Orchestrator);
        app.handle_key(key('9'));
        assert!(notice(&app).contains("No card 9"));
    }

    #[test]
    fn closing_a_child_asks_first() {
        let mut app = hub_app();
        app.handle_key(key('x'));
        assert!(app.modal.is_none() && notice(&app).contains("orchestrator stays"));
        app.handle_key(key('4')); // the running subagent
        app.handle_key(key('x'));
        assert!(app.modal.is_none() && notice(&app).contains("read-only"));
        app.handle_key(key('2'));
        app.handle_key(key('x'));
        let Some(Modal::Confirm(c)) = &app.modal else {
            panic!("confirm")
        };
        assert!(
            c.prompt.contains("\"editor\"") && c.prompt.contains("(mimir/editor-port) stays"),
            "{}",
            c.prompt
        );
        app.handle_key(code(KeyCode::Enter)); // the default is no
        assert!(app.outbox.is_empty());
        app.handle_key(key('x'));
        app.handle_key(key('y'));
        sent(
            &app,
            ClientMsg::CloseChild {
                session_id: "h1".into(),
                child_id: "c1".into(),
            },
        );
        // A closed child has no pane: its result is shown instead.
        app.handle_key(key('6'));
        app.handle_key(key('x'));
        assert!(app.modal.is_none() && notice(&app).contains("closed already"));
        app.handle_key(code(KeyCode::Enter));
        let Some(Modal::AgentView(v)) = &app.modal else {
            panic!("result")
        };
        assert!(v.rows.iter().any(|(_, l)| l == "  React 19 is in"));
        app.handle_key(key('q'));
        assert!(app.modal.is_none());
    }

    #[test]
    fn archiving_a_hub_uses_the_session_modal() {
        let mut app = hub_app();
        app.handle_key(key('X'));
        assert!(
            matches!(&app.modal, Some(Modal::Confirm(c)) if c.prompt.contains("Archive \"kb frontend\""))
        );
        app.handle_key(key('y'));
        assert!(matches!(
            &app.outbox[..],
            [ClientMsg::Archive { session_id, .. }] if session_id == "h1"
        ));
        app.outbox.clear();
        app.handle_key(key('A'));
        update(&mut app, |s| s.archived = true);
        assert_eq!(app.screen(), Screen::Hub);
        app.handle_key(key('X'));
        assert!(matches!(&app.outbox[..], [ClientMsg::Unarchive { .. }]));
    }

    #[test]
    fn converting_a_session_asks_first() {
        let mut app = app_with(fake_state());
        app.select_session("s1");
        app.outbox.clear();
        app.handle_key(key('H'));
        let Some(Modal::Confirm(c)) = &app.modal else {
            panic!("confirm")
        };
        assert_eq!(
            c.prompt,
            "Turn \"fix login\" into a hub? The agent restarts and resumes this conversation. [y/N]"
        );
        app.handle_key(key('n'));
        assert!(app.modal.is_none() && app.outbox.is_empty());
        app.handle_key(key('H'));
        app.handle_key(key('y'));
        sent(
            &app,
            ClientMsg::MakeHub {
                session_id: "s1".into(),
                pane_id: "s1-p1".into(),
            },
        );
        // When it has become one, its overview replaces the pane.
        let mut st = app.state.clone();
        st.sessions[0].hub = Some(Hub::new("s1-p1".into()));
        app.handle_server(ServerMsg::State(st));
        assert_eq!(app.screen(), Screen::Hub);
        assert!(app.attached.is_none());

        // Shells and run sessions are refused with a notice.
        app.select_session("s2");
        app.set_active_pane(1);
        app.handle_key(key('H'));
        assert!(app.modal.is_none() && notice(&app).contains("a shell can't be a hub"));
        let mut app = app_with(crate::sidebar::tests::factory_state());
        app.set_sel(Sel::Run("r1aaaaaa".into()));
        app.run_action(Action::RunOrchestrator);
        assert_eq!(app.screen(), Screen::Pane);
        assert!(notice(&app).contains("back to the run"));
        app.handle_key(key('H'));
        assert!(app.modal.is_none() && notice(&app).contains("builder run"));
    }

    #[test]
    fn log_takes_the_scroll_keys() {
        let mut app = hub_app();
        app.handle_key(key('L'));
        app.handle_key(key('k'));
        app.handle_key(key('k'));
        app.handle_key(key('k'));
        let ui = app.hub_ui_for("h1");
        assert!(ui.show_log);
        assert_eq!(ui.log_scroll, 2, "three lines");
        assert_eq!(app.sel, Some(Sel::Session("h1".into())));
        app.handle_key(code(KeyCode::Esc));
        assert!(!app.hub_ui_for("h1").show_log);
        assert_eq!(app.screen(), Screen::Hub);
    }

    #[test]
    fn grid_steps() {
        use Dir::*;
        // Five live cards in three columns (0 1 2 / 3 4), two finished (5, 6).
        let step = |i, d| grid_step(i, 7, 5, 3, d);
        assert_eq!([Left, Right, Up, Down].map(|d| step(0, d)), [0, 1, 0, 3]);
        assert_eq!([Left, Right, Up, Down].map(|d| step(2, d)), [1, 2, 2, 4]);
        assert_eq!([Left, Right, Up, Down].map(|d| step(3, d)), [3, 4, 0, 5]);
        assert_eq!([Left, Right, Up, Down].map(|d| step(4, d)), [3, 4, 1, 5]);
        assert_eq!([Left, Right, Up, Down].map(|d| step(5, d)), [5, 5, 4, 6]);
        assert_eq!([Left, Right, Up, Down].map(|d| step(6, d)), [6, 6, 5, 6]);
        // One column (or the list): up and down only.
        let step = |i, d| grid_step(i, 3, 2, 1, d);
        assert_eq!([Left, Right, Up, Down].map(|d| step(0, d)), [0, 0, 0, 1]);
        assert_eq!([Left, Right, Up, Down].map(|d| step(1, d)), [1, 1, 0, 2]);
        // Nothing finished below the last row.
        assert_eq!(grid_step(1, 2, 2, 2, Down), 1);
    }

    #[test]
    fn page_focus_moves_between_cards_as_laid_out() {
        let sub = |id: &str| HubFocus::Subagent(id.into());
        let here = Some(Sel::Session("h1".into()));
        let mut app = hub_app();
        // Cards: orchestrator c1 c2 / a1, then finished a2 c3.
        app.set_term_size(160, 50);
        assert!(!app.page_focused());
        app.handle_key(code(KeyCode::Tab));
        assert!(app.page_focused());
        assert_eq!(focus(&app), child("c1"));
        let press = |app: &mut App, c: char| {
            app.handle_key(key(c));
            assert_eq!(app.sel, Some(Sel::Session("h1".into())));
            focus(app)
        };
        assert_eq!(press(&mut app, 'l'), child("c2"));
        assert_eq!(press(&mut app, 'l'), child("c2"), "end of the row");
        assert_eq!(press(&mut app, 'j'), sub("a1"), "shorter last row");
        assert_eq!(press(&mut app, 'j'), sub("a2"), "the finished ones");
        assert_eq!(press(&mut app, 'l'), sub("a2"));
        assert_eq!(press(&mut app, 'j'), child("c3"));
        assert_eq!(press(&mut app, 'j'), child("c3"), "no wrap");
        assert_eq!(press(&mut app, 'k'), sub("a2"));
        assert_eq!(press(&mut app, 'k'), sub("a1"));
        assert_eq!(press(&mut app, 'k'), HubFocus::Orchestrator);
        app.handle_key(code(KeyCode::Right));
        app.handle_key(code(KeyCode::Down));
        assert_eq!((focus(&app), &app.sel), (sub("a1"), &here));

        // One column.
        app.set_term_size(70, 80);
        app.handle_key(key('1'));
        assert_eq!(press(&mut app, 'l'), HubFocus::Orchestrator);
        assert_eq!(press(&mut app, 'j'), child("c1"));
        assert_eq!(press(&mut app, 'j'), child("c2"));
        assert_eq!(press(&mut app, 'k'), child("c1"));
        // Too short for cards: the list, whatever the width.
        app.set_term_size(160, 18);
        assert_eq!(press(&mut app, 'l'), child("c1"));
        assert_eq!(press(&mut app, 'j'), child("c2"));
        assert_eq!(press(&mut app, 'k'), child("c1"));
    }

    #[test]
    fn page_focus_is_entered_and_left() {
        let mut app = hub_app();
        app.set_term_size(160, 50);
        let here = Some(Sel::Session("h1".into()));
        // Unfocused j/k move the sidebar.
        app.handle_key(key('k'));
        assert_ne!(app.sel, here);
        app.handle_key(key('j'));
        assert_eq!((&app.sel, app.page_focused()), (&here, false));
        // Esc and the leader both give the keys back.
        let leader = KeyEvent::new(app.leader.code, app.leader.mods);
        for out in [code(KeyCode::Esc), leader] {
            app.handle_key(key('l'));
            assert!(app.page_focused());
            app.handle_key(out);
            assert!(!app.page_focused());
            app.handle_key(key('k'));
            assert_ne!(app.sel, here);
            app.handle_key(key('j'));
            assert_eq!(app.sel, here);
        }
        // So does selecting another row.
        app.handle_key(code(KeyCode::Tab));
        app.select_session("s1");
        app.select_session("h1");
        assert!(!app.page_focused());
        // Enter and O open in one press and don't focus the page.
        let mut app = hub_app();
        app.set_term_size(160, 50);
        for open in [code(KeyCode::Enter), key('O')] {
            app.handle_key(open);
            assert_eq!(app.screen(), Screen::Pane);
            app.handle_key(code(KeyCode::Esc));
            assert_eq!((app.screen(), app.page_focused()), (Screen::Hub, false));
        }
        // Opened from a focused page, the focus is still there afterwards.
        app.handle_key(key('l'));
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(app.screen(), Screen::Pane);
        app.handle_key(code(KeyCode::Esc));
        assert_eq!((app.screen(), app.page_focused()), (Screen::Hub, true));
        // An open log takes j/k and esc first.
        app.handle_key(key('L'));
        app.handle_key(key('k'));
        app.handle_key(key('k'));
        assert_eq!(app.hub_ui_for("h1").log_scroll, 2);
        app.handle_key(code(KeyCode::Esc));
        assert!(app.page_focused() && !app.hub_ui_for("h1").show_log);
    }

    #[test]
    fn h_at_the_left_edge_goes_back_to_the_sidebar() {
        let sub = |id: &str| HubFocus::Subagent(id.into());
        let here = Some(Sel::Session("h1".into()));
        let mut app = hub_app();
        // Cards: orchestrator c1 c2 / a1, then finished a2 c3.
        app.set_term_size(160, 50);
        // h doesn't enter.
        app.handle_key(key('h'));
        app.handle_key(code(KeyCode::Left));
        assert_eq!(
            (app.page_focused(), focus(&app)),
            (false, HubFocus::Orchestrator)
        );
        assert_eq!(app.sel, here);
        // l from the sidebar only enters; the next one moves. From the second column h
        // moves and stays.
        app.handle_key(key('l'));
        assert_eq!(
            (app.page_focused(), focus(&app)),
            (true, HubFocus::Orchestrator)
        );
        app.handle_key(key('l'));
        assert_eq!(focus(&app), child("c1"));
        app.handle_key(key('h'));
        assert_eq!(
            (app.page_focused(), focus(&app)),
            (true, HubFocus::Orchestrator)
        );
        // From the first column of the first and of a later row, and from a finished
        // card, it leaves with the card kept.
        let leaves = |app: &mut App, card: HubFocus| {
            assert_eq!((app.page_focused(), focus(app)), (true, card.clone()));
            app.handle_key(key('h'));
            assert_eq!((app.page_focused(), focus(app)), (false, card));
            assert_eq!(app.sel, here);
        };
        leaves(&mut app, HubFocus::Orchestrator);
        app.handle_key(key('4'));
        leaves(&mut app, sub("a1"));
        app.handle_key(key('5'));
        leaves(&mut app, sub("a2"));
        // One column.
        app.set_term_size(70, 80);
        app.handle_key(key('2'));
        leaves(&mut app, child("c1"));
        // The list.
        app.set_term_size(160, 18);
        app.handle_key(key('3'));
        leaves(&mut app, child("c2"));
        // The shown log keeps the page.
        app.handle_key(code(KeyCode::Tab));
        app.handle_key(key('L'));
        app.handle_key(key('h'));
        assert!(app.page_focused() && app.hub_ui_for("h1").show_log);
        app.handle_key(key('L'));
        // Repeating it changes nothing; j then moves the sidebar.
        app.set_term_size(70, 80);
        app.handle_key(key('h'));
        app.handle_key(key('h'));
        app.handle_key(key('h'));
        assert_eq!((&app.sel, &app.page_focus), (&here, &None));
        app.handle_key(key('k'));
        assert_ne!(app.sel, here);
    }

    #[test]
    fn a_pane_opened_from_the_page_keeps_the_keys() {
        let here = Some(Sel::Session("h1".into()));
        let mut app = hub_app();
        app.handle_key(key('O'));
        assert!(app.sidebar_away());
        // j/k and the arrows leave the sidebar alone.
        for k in [key('j'), key('k'), code(KeyCode::Down), code(KeyCode::Up)] {
            app.handle_key(k);
            assert_eq!((&app.sel, app.screen()), (&here, Screen::Pane));
        }
        // h goes to the tab on the left, and from the first one back to the overview.
        app.handle_key(key('l'));
        assert_eq!(app.attached.as_deref(), Some("h1-c1"));
        app.handle_key(key('h'));
        assert_eq!(app.attached.as_deref(), Some("h1-p1"));
        app.handle_key(key('h'));
        assert_eq!((app.screen(), app.sidebar_away()), (Screen::Hub, false));
        // A normal session's pane is not opened from a page.
        app.select_session("s1");
        assert!(!app.sidebar_away());
        app.handle_key(key('j'));
        assert_ne!(app.sel, Some(Sel::Session("s1".into())));
    }

    #[test]
    fn l_from_the_sidebar_keeps_the_card() {
        let mut app = hub_app();
        app.set_term_size(160, 50);
        for right in [key('l'), code(KeyCode::Right)] {
            app.handle_key(right);
            assert_eq!(
                (app.page_focused(), focus(&app)),
                (true, HubFocus::Orchestrator)
            );
            app.handle_key(right);
            assert_eq!(focus(&app), child("c1"));
            app.handle_key(code(KeyCode::Esc));
            app.handle_key(right);
            assert_eq!((app.page_focused(), focus(&app)), (true, child("c1")));
            app.handle_key(key('h'));
            app.handle_key(key('h'));
            assert!(!app.page_focused());
        }
    }

    #[test]
    fn subagent_view_pages_and_stops() {
        let mut app = hub_app();
        app.handle_key(key('4'));
        app.handle_key(key('4'));
        assert_eq!(app.screen(), Screen::Hub, "it has no pane");
        let read = |app: &mut App| -> Vec<u64> {
            app.outbox
                .drain(..)
                .filter_map(|m| match m {
                    ClientMsg::ReadSubagent {
                        session_id,
                        agent_id,
                        offset,
                    } => {
                        assert_eq!((session_id.as_str(), agent_id.as_str()), ("h1", "a1"));
                        Some(offset)
                    }
                    _ => None,
                })
                .collect()
        };
        let text = |agent: &str, from, offset, lines: &[&str]| ServerMsg::SubagentText {
            session_id: "h1".into(),
            agent_id: agent.into(),
            from,
            offset,
            lines: lines.iter().map(|l| l.to_string()).collect(),
        };
        let rows = |app: &App| match &app.modal {
            Some(Modal::AgentView(v)) => (v.rows.len(), v.up),
            _ => panic!("view"),
        };
        assert_eq!(read(&mut app), [0], "asks when opened");
        // One request at a time.
        let t0 = Instant::now();
        app.tick(t0 + Duration::from_secs(5));
        assert!(read(&mut app).is_empty());
        app.handle_server(text("a2", 0, 50, &["not mine"]));
        assert_eq!(rows(&app).0, 0);
        app.handle_server(text("a1", 0, 100, &["> look", "· Read src/m1.rs"]));
        assert_eq!(rows(&app), (2, 0));
        // At most one a second.
        app.tick(t0 + Duration::from_millis(200));
        assert!(read(&mut app).is_empty());
        app.tick(t0 + Duration::from_secs(6));
        assert_eq!(read(&mut app), [100]);
        // A reply to an old offset is ignored; the right one is taken.
        app.handle_server(text("a1", 0, 100, &["> look"]));
        assert_eq!(rows(&app).0, 2);
        let many: Vec<String> = (0..100).map(|i| format!("line {i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        app.handle_server(text("a1", 100, 900, &many));
        assert_eq!(rows(&app), (102, 0), "follows the end");
        // Scrolled up, new lines don't move it.
        app.handle_key(key('k'));
        app.handle_key(key('k'));
        app.tick(t0 + Duration::from_secs(8));
        app.handle_server(text("a1", 900, 950, &["more", "and more"]));
        assert_eq!(rows(&app), (104, 4));
        app.handle_key(key('G'));
        assert_eq!(rows(&app), (104, 0));

        // It ends. What it wrote last is still read, then the polling stops.
        update(&mut app, |s| {
            s.hub.as_mut().unwrap().subagents[0].state = SubagentState::Finished
        });
        read(&mut app);
        app.tick(t0 + Duration::from_secs(20));
        assert_eq!(read(&mut app), [950]);
        app.handle_server(text("a1", 950, 980, &["done"]));
        app.tick(t0 + Duration::from_secs(22));
        assert_eq!(read(&mut app), [980]);
        app.handle_server(text("a1", 980, 980, &[]));
        app.tick(t0 + Duration::from_secs(60));
        assert!(read(&mut app).is_empty());

        // Closed: nothing is asked and a late reply is dropped.
        app.handle_key(code(KeyCode::Esc));
        app.handle_server(text("a1", 980, 990, &["late"]));
        app.tick(t0 + Duration::from_secs(90));
        assert!(app.modal.is_none() && read(&mut app).is_empty());
    }

    #[test]
    fn subagent_view_retries_after_an_error() {
        let mut app = hub_app();
        app.handle_key(key('4'));
        app.handle_key(key('4'));
        app.outbox.clear();
        app.handle_server(ServerMsg::Error("no transcript yet".into()));
        let t0 = Instant::now();
        app.tick(t0 + Duration::from_secs(2));
        assert!(app.outbox.is_empty());
        app.tick(t0 + Duration::from_secs(12));
        assert!(matches!(
            app.outbox.last(),
            Some(ClientMsg::ReadSubagent { offset: 0, .. })
        ));
    }

    #[test]
    fn long_lines_wrap_and_rewrap() {
        let mut v = AgentView::new("t".into(), (46, 14), None);
        v.append(vec![format!("  {}", "word ".repeat(20)), String::new()]);
        let n = v.rows.len();
        assert!(n > 3, "{:?}", v.rows);
        assert!(v.rows[..n - 1].iter().all(|(_, l)| l.starts_with("  word")));
        assert!(v.rows.iter().all(|(_, l)| l.chars().count() <= 38));
        v.resize((200, 14));
        assert_eq!(v.rows.len(), 2);
    }

    #[test]
    fn new_dialog_creates_a_hub() {
        let mut app = app_with(fake_state());
        app.select_session("s1");
        app.outbox.clear();
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter));
        app.handle_key(code(KeyCode::Up)); // kind
        app.handle_key(code(KeyCode::Right));
        let fields = |app: &App| match &app.modal {
            Some(Modal::New(m)) => (m.kind, m.fields()),
            _ => panic!("new"),
        };
        let (kind, hub_fields) = fields(&app);
        assert_eq!(kind, NewKind::Hub);
        app.handle_key(code(KeyCode::Left));
        assert_eq!(fields(&app), (NewKind::Normal, hub_fields));
        app.handle_key(code(KeyCode::Right));
        app.handle_key(code(KeyCode::Down)); // title
        for c in "kb".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(code(KeyCode::Tab)); // worktree
        app.handle_key(key(' ')); // no
        // The agent has to be claude.
        app.handle_key(code(KeyCode::Tab));
        app.handle_key(code(KeyCode::Right));
        let submit = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        app.handle_key(submit);
        assert!(app.outbox.is_empty() && notice(&app).contains("claude"));
        app.handle_key(code(KeyCode::Right));
        app.handle_key(submit);
        sent(
            &app,
            ClientMsg::CreateSession {
                project_id: "p1".into(),
                title: "kb".into(),
                worktree: false,
                branch: None,
                agent: "claude".into(),
                hub: true,
            },
        );
        // Remembered for the project.
        assert_eq!(app.new_defaults["p1"].kind, NewKind::Hub);
        app.handle_key(key('N'));
        app.handle_key(code(KeyCode::Enter));
        assert_eq!(fields(&app).0, NewKind::Hub);
    }

    #[test]
    fn palette_offers_what_applies() {
        let actions =
            |app: &App| -> Vec<Action> { app.palette().commands.iter().map(|(_, a)| *a).collect() };
        let mut app = hub_app();
        let v = actions(&app);
        assert!(v.contains(&Action::HubDiff) && !v.contains(&Action::MakeHub));
        app.select_session("s1");
        let v = actions(&app);
        assert!(!v.contains(&Action::HubDiff) && v.contains(&Action::MakeHub));
    }
}
