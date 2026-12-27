//! A hub session's overview: the orchestrator's own summary and threads, a card per agent
//! (orchestrator, children, built-in subagents), queued messages, tokens and the log.

use super::common::{card_time, card_title, fill_bg, panel, toolbar, truncate};
use super::run::draw_log;
use super::run_tokens::{TokenView, draw_view, view_height};
use super::{fmt_tokens_short, popup};
use crate::app::hub::{AgentView, agent_view_size, cards, live_cards};
use crate::app::{App, HubFocus};
use crate::keymap::Action;
use crate::model::{Session, Status, now_secs};
use crate::runs::{fmt_elapsed, fmt_span};
use crate::theme;
use mimir_core::hub::{Hub, SubagentState, ThreadState};
use mimir_core::usage::TokenTotals;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// Marks hubs in the sidebar and headers.
pub const GLYPH: &str = "⬡";
pub const COLOR: Color = theme::PURPLE;

/// Height of a card, borders included, and the narrowest one worth drawing.
const CARD_H: u16 = 5;
const CARD_MIN_W: u16 = 38;
/// A tool call older than this is dimmed.
const DOING_FRESH_SECS: u64 = 30;
/// Fewest rows that leave room for the token panel.
const TOKENS_MIN_H: u16 = 30;

/// The overview's parts and their contents.
struct Page<'a> {
    summary: Vec<Line<'static>>,
    threads: Vec<Line<'static>>,
    queued: Option<Line<'static>>,
    tokens: TokenView<'a>,
    head: Rect,
    sum: Rect,
    thr: Rect,
    queue: Rect,
    /// Cards, tokens and log.
    rest: Rect,
}

fn page<'a>(s: &'a Session, h: &'a Hub, area: Rect, now: u64) -> Page<'a> {
    let w = area.width as usize;
    let summary = summary_lines(h, w, now, if area.height >= TOKENS_MIN_H { 4 } else { 2 });
    let threads = thread_lines(h, w, (area.height as usize / 5).clamp(2, 10));
    let queued = queued_line(s, h, w);
    let [head, sum, thr, queue, rest] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(summary.len() as u16),
        Constraint::Length(threads.len() as u16),
        Constraint::Length(u16::from(queued.is_some())),
        Constraint::Min(3),
    ])
    .areas(area);
    Page {
        summary,
        threads,
        queued,
        tokens: token_view(s, h, now),
        head,
        sum,
        thr,
        queue,
        rest,
    }
}

impl Page<'_> {
    /// The cards, the token panel and the log within `rest`. The cards take what they
    /// need; the log gets the rest, but always a few lines.
    fn lower(&self, h: &Hub) -> [Rect; 3] {
        let (area, rest) = (self.head.union(self.rest), self.rest);
        let tokens_h = if area.height >= TOKENS_MIN_H && self.tokens.total.total() > 0 {
            view_height(&self.tokens, area.width)
        } else {
            0
        };
        let log_min = if rest.height >= 24 { 7 } else { 4 };
        let tokens_h = if rest.height >= tokens_h + log_min + 2 * CARD_H {
            tokens_h
        } else {
            0
        };
        let room = rest.height.saturating_sub(tokens_h + log_min).max(3);
        Layout::vertical([
            Constraint::Length(cards_height(h, area.width).min(room)),
            Constraint::Length(tokens_h),
            Constraint::Min(0),
        ])
        .areas(rest)
    }
}

pub fn draw(f: &mut Frame, app: &App, s: &Session, area: Rect) {
    let Some(h) = &s.hub else { return };
    let now = now_secs();
    let ui = app.hub_ui_for(&s.id);
    let p = page(s, h, area, now);
    let [agents, tok, log] = p.lower(h);
    header(f, app, s, h, p.head, now);
    f.render_widget(Paragraph::new(p.summary), p.sum);
    f.render_widget(Paragraph::new(p.threads), p.thr);
    if let Some(l) = p.queued {
        f.render_widget(l, p.queue);
    }
    if ui.show_log {
        return draw_log(f, &h.log, true, ui.log_scroll, p.rest);
    }
    draw_cards(f, app, s, h, agents, now);
    if tok.height > 0 {
        draw_view(f, &p.tokens, tok, now);
    }
    if log.height > 2 {
        draw_log(f, &h.log, false, 0, log);
    }
}

/// Columns the live cards are drawn in: 1 when they are a list (or not drawn at all).
pub fn grid_columns(app: &App, s: &Session, h: &Hub) -> usize {
    if app.hub_ui_for(&s.id).show_log {
        return 1;
    }
    let (cols, rows) = app.term_size;
    let screen = super::layout(Rect::new(0, 0, cols, rows), app.sidebar_layout_width());
    let [agents, ..] = page(s, h, screen.page(), now_secs()).lower(h);
    let all = cards(h);
    let focus = app.hub_focus(&s.id, h);
    let at = all.iter().position(|f| *f == focus).unwrap_or(0);
    let n_live = live_cards(h);
    let grid = card_grid(agents, n_live, all.len() - n_live, at);
    if grid.fits { grid.cols as usize } else { 1 }
}

/// Title, status, children and tokens; then the action chips.
fn header(f: &mut Frame, app: &App, s: &Session, h: &Hub, area: Rect, now: u64) {
    let proj = app
        .state
        .project(&s.project_id)
        .map_or("?", |p| p.name.as_str());
    let orch = pane_status(s, &h.orchestrator_pane);
    let open = h.open_children().count();
    let (label, color) = if s.archived {
        ("archived", theme::DIM)
    } else {
        status_label(orch, false)
    };
    let mut right = format!(
        "{label} · {open} {} · {} tokens",
        if open == 1 { "child" } else { "children" },
        fmt_tokens_short(s.hub_tokens().total())
    );
    // Panes that are no card (e.g. shells) are reached from an attached pane.
    let others = other_panes(s, h).count();
    if others > 0 {
        right.push_str(&format!(" · {others} other pane"));
        if others > 1 {
            right.push('s');
        }
    }
    let wide = format!(
        "{proj} · {} · {right}",
        fmt_elapsed(now.saturating_sub(s.created_at))
    );
    let w = area.width as usize;
    if wide.chars().count() + s.title.chars().count() + 6 <= w {
        right = wide;
    }
    if right.chars().count() + 18 > w {
        right = right.replace(" tokens", "");
    }
    let right = truncate(&right, w.saturating_sub(14));
    let used = 4 + right.chars().count();
    let name = truncate(&s.title, w.saturating_sub(used + 1));
    let pad = w.saturating_sub(used + name.chars().count());
    f.render_widget(
        Line::from(vec![
            Span::styled(format!(" {GLYPH} "), theme::bold(COLOR)),
            Span::styled(name, theme::bold(theme::TEXT)),
            Span::raw(" ".repeat(pad)),
            Span::styled(right, Style::default().fg(color)),
            Span::raw(" "),
        ]),
        Rect { height: 1, ..area },
    );
    let mut actions = vec![
        (Action::HubOpen, "open"),
        (Action::HubOrchestrator, "orchestrator"),
        (Action::HubDiff, "diff"),
        (Action::HubCloseChild, "close child"),
        (Action::HubLog, "log"),
        (
            Action::HubArchive,
            if s.archived { "unarchive" } else { "archive" },
        ),
    ];
    if open == 0 {
        actions.retain(|(a, _)| *a != Action::HubCloseChild);
    }
    if area.height > 1 {
        f.render_widget(
            toolbar(app, &actions, w),
            Rect {
                y: area.y + 1,
                height: 1,
                ..area
            },
        );
    }
}

/// One line of text: line breaks and runs of blanks become single spaces.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The orchestrator's summary and how old it is.
fn summary_lines(h: &Hub, w: usize, now: u64, max: usize) -> Vec<Line<'static>> {
    let inner = w.saturating_sub(2);
    if h.summary.trim().is_empty() {
        let text = if h.status_at > 0 {
            "No summary, only threads"
        } else {
            "No status reported yet"
        };
        return vec![Line::from(Span::styled(format!(" {text}"), theme::dim()))];
    }
    let age = format!(
        "({} ago)",
        fmt_elapsed(now.saturating_sub(h.status_at.min(now)))
    );
    let mut lines = super::run::wrap_text(&one_line(&h.summary), inner);
    if lines.len() > max {
        lines.truncate(max);
        if let Some(l) = lines.last_mut() {
            *l = truncate(&format!("{l} …"), inner);
        }
    }
    let last = lines.pop().unwrap_or_default();
    let room = inner.saturating_sub(age.chars().count() + 1);
    let mut out: Vec<Line> = lines
        .into_iter()
        .map(|l| Line::from(Span::styled(format!(" {l}"), theme::text())))
        .collect();
    out.push(Line::from(vec![
        Span::styled(format!(" {} ", truncate(&last, room)), theme::text()),
        Span::styled(age, theme::dim()),
    ]));
    out
}

/// Threads grouped as waiting on you, open and done, in at most `max` lines.
fn thread_lines(h: &Hub, w: usize, max: usize) -> Vec<Line<'static>> {
    const LABEL: usize = 16;
    let mut lines = vec![];
    for (state, label, glyph, color) in [
        (ThreadState::Waiting, "waiting on you", "◆", theme::AMBER),
        (ThreadState::Open, "open", "●", theme::BLUE),
        (ThreadState::Done, "done", "✓", theme::DIM),
    ] {
        for (i, t) in h.threads.iter().filter(|t| t.state == state).enumerate() {
            let done = state == ThreadState::Done;
            let text = if done { theme::dim() } else { theme::text() };
            lines.push(Line::from(vec![
                Span::styled(
                    format!(" {:<LABEL$}", if i == 0 { label } else { "" }),
                    Style::default().fg(color),
                ),
                Span::styled(format!("{glyph} "), Style::default().fg(color)),
                Span::styled(
                    truncate(&one_line(&t.text), w.saturating_sub(LABEL + 4)),
                    text,
                ),
            ]));
        }
    }
    if lines.len() > max {
        let hidden = lines.len() - (max - 1);
        lines.truncate(max - 1);
        lines.push(Line::from(Span::styled(
            format!(" {:<LABEL$}… {hidden} more threads", ""),
            theme::dim(),
        )));
    }
    lines
}

/// "2 results waiting", and why they are not delivered yet.
fn queued_line(s: &Session, h: &Hub, w: usize) -> Option<Line<'static>> {
    if h.inbox.is_empty() {
        return None;
    }
    let (up, down): (Vec<_>, Vec<_>) = h
        .inbox
        .iter()
        .partition(|m| m.to_pane == h.orchestrator_pane);
    let mut parts = vec![];
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    if !up.is_empty() {
        let results = up
            .iter()
            .all(|m| h.children.iter().any(|c| c.name == m.from));
        let what = if results { "result" } else { "message" };
        let why = match pane_status(s, &h.orchestrator_pane) {
            Some(Status::Working | Status::Waiting) => "orchestrator busy",
            Some(Status::Exited) | None => "orchestrator not running",
            _ => "until the orchestrator is idle and has no unsent text",
        };
        parts.push(format!("{} waiting, held: {why}", count(up.len(), what)));
    }
    if !down.is_empty() {
        let mut to: Vec<String> = down.iter().map(|m| h.pane_name(&m.to_pane)).collect();
        to.dedup();
        parts.push(format!(
            "{} waiting for {}",
            count(down.len(), "message"),
            to.join(", ")
        ));
    }
    Some(Line::from(Span::styled(
        truncate(&format!(" ✉ {}", parts.join(" · ")), w),
        Style::default().fg(theme::AMBER),
    )))
}

fn pane_status(s: &Session, pane_id: &str) -> Option<Status> {
    s.panes.iter().find(|p| p.id == pane_id).map(|p| p.status)
}

/// Panes of the session that belong to neither the orchestrator nor an open child.
fn other_panes<'a>(
    s: &'a Session,
    h: &'a Hub,
) -> impl Iterator<Item = &'a crate::model::Pane> + 'a {
    s.panes.iter().filter(|p| h.role_of(&p.id).is_none())
}

/// A pane's status as a label; `reported`: a child whose result is in.
fn status_label(st: Option<Status>, reported: bool) -> (&'static str, Color) {
    match st {
        Some(Status::Waiting) => ("needs input", theme::RED),
        Some(Status::Working) => ("working", theme::BLUE),
        Some(Status::Idle) if reported => ("reported", theme::GREEN),
        Some(Status::Idle) => ("idle", theme::MUTED),
        Some(Status::Exited) | None => ("exited", theme::CORAL),
    }
}

// ---- cards ----

/// What a card shows, whatever kind of agent it is.
struct Card {
    focus: HubFocus,
    name: String,
    model: Option<String>,
    effort: Option<String>,
    glyph: &'static str,
    label: &'static str,
    color: Color,
    /// The last tool call and whether it is recent, or the result.
    doing: String,
    fresh: bool,
    result: String,
    elapsed: u64,
    tokens: u64,
    context: Option<u64>,
    /// Worktree branch, or who started a built-in subagent.
    place: String,
    /// Closed or ended: listed dimmed below the others.
    finished: bool,
}

fn all_cards(app: &App, s: &Session, h: &Hub, now: u64) -> Vec<Card> {
    let pane = |id: &str| s.panes.iter().find(|p| p.id == id);
    let glyph = |st: Option<Status>| match st {
        Some(st) => theme::status_dot(st, app.frame).0,
        None => "×",
    };
    let model_of = |p: Option<&crate::model::Pane>| {
        let t = p?.token_totals();
        let (id, _) = t.models.iter().max_by_key(|(_, m)| m.output)?;
        Some(id.strip_prefix("claude-").unwrap_or(id).to_string())
    };
    cards(h)
        .into_iter()
        .filter_map(|focus| match &focus {
            HubFocus::Orchestrator => {
                let p = pane(&h.orchestrator_pane);
                let st = p.map(|p| p.status);
                let (label, color) = status_label(st, false);
                Some(Card {
                    name: "orchestrator".into(),
                    model: model_of(p),
                    effort: None,
                    glyph: glyph(st),
                    label,
                    color,
                    doing: one_line(&h.doing),
                    fresh: st == Some(Status::Working)
                        && now.saturating_sub(h.doing_at) <= DOING_FRESH_SECS,
                    result: String::new(),
                    elapsed: now.saturating_sub(s.created_at),
                    tokens: p.map_or(0, |p| p.token_totals().total()),
                    context: p.and_then(|p| p.context_tokens),
                    place: s
                        .worktree
                        .as_ref()
                        .map(|w| format!("⎇ {}", w.branch))
                        .unwrap_or_default(),
                    finished: false,
                    focus,
                })
            }
            HubFocus::Child(id) => {
                let c = h.children.iter().find(|c| &c.id == id)?;
                let closed = c.closed_at.is_some();
                let p = pane(&c.pane_id).filter(|_| !closed);
                let st = p.map(|p| p.status);
                let reported = !c.pending && !c.result.trim().is_empty();
                let (glyph, (label, color)) = if closed {
                    ("✓", ("closed", theme::DIM))
                } else if st == Some(Status::Idle) && reported {
                    ("✓", status_label(st, true))
                } else {
                    (glyph(st), status_label(st, false))
                };
                let end = match (c.closed_at, c.finished_at) {
                    (_, Some(t)) if !c.pending => t,
                    (Some(t), _) => t,
                    _ => now,
                };
                Some(Card {
                    name: c.name.clone(),
                    model: c.model.clone().or_else(|| model_of(p)),
                    effort: c.effort.clone(),
                    glyph,
                    label,
                    color,
                    doing: one_line(&c.doing),
                    fresh: st == Some(Status::Working)
                        && now.saturating_sub(c.doing_at) <= DOING_FRESH_SECS,
                    result: if reported || closed {
                        one_line(&c.result)
                    } else {
                        String::new()
                    },
                    elapsed: end.saturating_sub(c.started_at.min(end)),
                    tokens: p.map_or_else(|| c.tokens.total(), |p| p.token_totals().total()),
                    context: p.and_then(|p| p.context_tokens),
                    place: c
                        .worktree
                        .as_ref()
                        .map(|w| format!("⎇ {}", w.branch))
                        .unwrap_or_default(),
                    finished: closed,
                    focus,
                })
            }
            HubFocus::Subagent(id) => {
                let a = h.subagents.iter().find(|a| &a.id == id)?;
                let running = a.state == SubagentState::Running;
                let (glyph, label, color) = match a.state {
                    SubagentState::Running => (theme::spinner(app.frame), "running", theme::BLUE),
                    SubagentState::Finished => ("✓", "finished", theme::DIM),
                    SubagentState::Stopped => ("×", "stopped", theme::DIM),
                };
                let name = one_line(&a.description);
                let end = if running { now } else { a.last_at };
                Some(Card {
                    name: if name.is_empty() {
                        a.agent_type.clone()
                    } else {
                        name
                    },
                    model: a.model.clone(),
                    effort: None,
                    glyph,
                    label,
                    color,
                    doing: one_line(&a.doing),
                    fresh: running && now.saturating_sub(a.last_at) <= DOING_FRESH_SECS,
                    result: String::new(),
                    elapsed: end.saturating_sub(a.started_at.min(end)),
                    tokens: a.tokens.total(),
                    context: None,
                    place: format!("built-in, read-only · from {}", h.pane_name(&a.pane_id)),
                    finished: !running,
                    focus,
                })
            }
        })
        .collect()
}

impl Card {
    fn live(&self, width: usize) -> Line<'static> {
        let w = width.saturating_sub(2);
        if !self.result.is_empty() {
            return Line::from(Span::styled(
                format!("✓ {}", truncate(&self.result, w)),
                Style::default().fg(if self.finished {
                    theme::DIM
                } else {
                    theme::GREEN
                }),
            ));
        }
        if self.doing.is_empty() {
            return Line::default();
        }
        let style = if self.fresh {
            theme::text()
        } else {
            theme::dim()
        };
        Line::from(vec![
            Span::styled("· ", theme::dim()),
            Span::styled(truncate(&self.doing, w), style),
        ])
    }

    /// "120k tokens · 45k context".
    fn usage(&self) -> String {
        let mut s = format!("{} tokens", fmt_tokens_short(self.tokens));
        if let Some(c) = self.context {
            s.push_str(&format!(" · {} context", fmt_tokens_short(c)));
        }
        s
    }
}

fn columns(width: u16, live: usize) -> u16 {
    (width / CARD_MIN_W).clamp(1, 3).min(live.max(1) as u16)
}

/// Rows the agents would like: every live one as a card, a line per finished one.
fn cards_height(h: &Hub, width: u16) -> u16 {
    let live = live_cards(h);
    let finished = cards(h).len() - live;
    let rows = live.div_ceil(columns(width, live) as usize) as u16;
    // Finished ones never push the tokens and log away on their own.
    rows * CARD_H + (finished as u16).min(5) + u16::from(finished > 0)
}

/// How the live cards fit their area.
struct Grid {
    cols: u16,
    height: u16,
    /// Rows left for them beside the finished ones.
    room: u16,
    /// They are drawn as cards, not as a list.
    fits: bool,
}

/// `at`: the focused card among all of them.
fn card_grid(area: Rect, n_live: usize, n_done: usize, at: usize) -> Grid {
    // The finished part: a line per agent under its heading when one is focused, else as
    // many as are left over, at least the count.
    let done_min = match (n_done as u16, at >= n_live) {
        (0, _) => 0,
        (_, false) => 1,
        (n, true) => (n + 2).min((area.height / 2).max(4)).min(area.height),
    };
    let cols = columns(area.width, n_live);
    let height = (n_live as u16).div_ceil(cols) * CARD_H;
    let room = area.height - done_min;
    Grid {
        cols,
        height,
        room,
        fits: height <= room,
    }
}

/// Live agents as cards (or one line each when there is no room), finished ones as dimmed
/// lines below, or just a count. The focused one is always in view.
fn draw_cards(f: &mut Frame, app: &App, s: &Session, h: &Hub, area: Rect, now: u64) {
    if area.height == 0 {
        return;
    }
    let all = all_cards(app, s, h, now);
    let focus = app.hub_focus(&s.id, h);
    let at = all.iter().position(|c| c.focus == focus).unwrap_or(0);
    let n_live = all.iter().take_while(|c| !c.finished).count();
    let (live, done) = all.split_at(n_live);
    let grid = card_grid(area, n_live, done.len(), at);
    let cols = grid.cols;
    let live_h = if grid.fits {
        for (i, c) in live.iter().enumerate() {
            let row = Rect {
                y: area.y + (i as u16 / cols) * CARD_H,
                height: CARD_H,
                ..area
            };
            let cells = Layout::horizontal(vec![Constraint::Ratio(1, cols as u32); cols as usize])
                .split(row);
            draw_card(f, app, c, i, i == at, cells[i % cols as usize]);
        }
        grid.height
    } else {
        // One line each, plus two of details under the focused one.
        let want = n_live as u16 + if at < n_live { 2 } else { 0 };
        let hgt = want.min(grid.room);
        list(
            f,
            live,
            0,
            at,
            Rect {
                height: hgt,
                ..area
            },
        );
        hgt
    };
    let rest = Rect {
        y: area.y + live_h,
        height: area.height - live_h,
        ..area
    };
    if done.is_empty() || rest.height == 0 {
        return;
    }
    let key = super::common::key_of(app, Action::HubNext);
    let shown = (rest.height as usize - 1).min(done.len());
    let hint = if shown < done.len() {
        format!("  {key} to browse")
    } else {
        String::new()
    };
    f.render_widget(
        Line::from(vec![
            Span::styled(format!(" ✓ {} finished", done.len()), theme::muted()),
            Span::styled(hint, theme::dim()),
        ]),
        Rect { height: 1, ..rest },
    );
    list(
        f,
        done,
        n_live,
        at,
        Rect {
            y: rest.y + 1,
            height: rest.height - 1,
            ..rest
        },
    );
}

fn draw_card(f: &mut Frame, app: &App, c: &Card, i: usize, focused: bool, rect: Rect) {
    let room = (rect.width as usize).saturating_sub(24);
    let head = card_title(
        (i < 9).then_some(i + 1),
        &truncate(&c.name, room.max(8)),
        &[c.model.as_deref(), c.effort.as_deref()],
    );
    let mut block = panel(head, focused).title(card_time(c.elapsed, c.label == "reported"));
    if !focused {
        if c.color == theme::RED {
            block = block.border_style(Style::default().fg(theme::pulse_of(c.color, app.frame)));
        } else if c.label == "reported" {
            block = block.border_style(Style::default().fg(c.color));
        }
    }
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    let w = inner.width as usize;
    let used = c.label.chars().count() + 5;
    let status = Line::from(vec![
        Span::styled(format!("{} ", c.glyph), Style::default().fg(c.color)),
        Span::styled(c.label, Style::default().fg(c.color)),
        Span::styled(
            if c.place.is_empty() {
                String::new()
            } else {
                format!(" · {}", truncate(&c.place, w.saturating_sub(used)))
            },
            theme::dim(),
        ),
    ]);
    f.render_widget(
        Paragraph::new(vec![
            status,
            c.live(w),
            Line::from(Span::styled(truncate(&c.usage(), w), theme::muted())),
        ]),
        inner,
    );
}

/// One line per agent (`first`: index of the first one among all cards), with two lines of
/// details under the focused one, scrolled so that it stays in view.
fn list(f: &mut Frame, items: &[Card], first: usize, at: usize, area: Rect) {
    let (w, h) = (area.width as usize, area.height as usize);
    if h == 0 {
        return;
    }
    let focused = at.checked_sub(first).filter(|k| *k < items.len());
    // Few rows: the focused line without its details.
    let detail = if h >= 4 { 2 } else { 0 };
    let start = focused.map_or(0, |k| (k + 1 + detail).saturating_sub(h));
    let mut lines = vec![];
    for (k, c) in items.iter().enumerate().skip(start) {
        if lines.len() >= h {
            break;
        }
        let sel = focused == Some(k);
        lines.push(list_line(c, first + k, sel, w));
        if sel && detail > 0 {
            let mut place = c.usage();
            for extra in [
                c.place.clone(),
                [c.model.as_deref(), c.effort.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" "),
            ] {
                if !extra.is_empty() {
                    place.push_str(&format!(" · {extra}"));
                }
            }
            let mut live = c.live(w.saturating_sub(6));
            live.spans.insert(0, Span::raw("      "));
            lines.push(live);
            lines.push(Line::from(Span::styled(
                format!("      {}", truncate(&place, w.saturating_sub(6))),
                theme::muted(),
            )));
        }
    }
    lines.truncate(h);
    for (y, l) in (area.y..).zip(lines) {
        let row = Rect {
            y,
            height: 1,
            ..area
        };
        if let Some(bg) = l.style.bg {
            f.buffer_mut().set_style(row, Style::default().bg(bg));
        }
        f.render_widget(l, row);
    }
}

fn list_line(c: &Card, i: usize, focused: bool, w: usize) -> Line<'static> {
    let key = if i < 9 {
        format!(" {} ", i + 1)
    } else {
        "   ".into()
    };
    let right = format!("{} {:>7}", c.label, fmt_span(c.elapsed));
    let right_w = right.chars().count() + 1;
    let room = w.saturating_sub(5 + right_w);
    let name_w = room.min(28);
    let name = truncate(&c.name, name_w);
    let text = if c.result.is_empty() {
        &c.doing
    } else {
        &c.result
    };
    let text = truncate(text, room.saturating_sub(name_w + 2));
    let quiet = c.finished && !focused;
    let mut line = Line::from(vec![
        Span::styled(key, theme::dim()),
        Span::styled(format!("{} ", c.glyph), Style::default().fg(c.color)),
        Span::styled(
            format!("{name:<name_w$}"),
            if quiet {
                theme::dim()
            } else {
                theme::bold(theme::TEXT)
            },
        ),
        Span::styled(
            format!(
                "{:<width$}",
                if text.is_empty() {
                    String::new()
                } else {
                    format!("  {text}")
                },
                width = room - name_w
            ),
            theme::dim(),
        ),
        Span::styled(
            right,
            if quiet {
                theme::dim()
            } else {
                Style::default().fg(c.color)
            },
        ),
    ]);
    if focused {
        line = line.style(Style::default().bg(theme::SELECTED_BG));
    }
    line
}

// ---- tokens ----

/// Usage per agent: orchestrator, each open child, other panes, built-in subagents together
/// and everything closed together. Adds up to `Session::hub_tokens`.
fn token_view<'a>(s: &'a Session, h: &'a Hub, now: u64) -> TokenView<'a> {
    let of = |id: &str| {
        s.panes
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.token_totals())
            .unwrap_or_default()
    };
    let sum = |it: &mut dyn Iterator<Item = &TokenTotals>| {
        let mut t = TokenTotals::default();
        it.for_each(|x| t.add(x));
        t
    };
    let mut rows = vec![("orchestrator".to_string(), of(&h.orchestrator_pane))];
    rows.extend(h.open_children().map(|c| (c.name.clone(), of(&c.pane_id))));
    let mut others = TokenTotals::default();
    other_panes(s, h).for_each(|p| others.add(&p.token_totals()));
    let builtin = sum(&mut h.subagents.iter().map(|a| &a.tokens));
    let closed = sum(&mut h
        .children
        .iter()
        .filter(|c| c.closed_at.is_some())
        .map(|c| &c.tokens)
        .chain([&h.retired_tokens]));
    rows.extend(
        [
            ("other panes", others),
            ("built-in", builtin),
            ("closed", closed),
        ]
        .into_iter()
        .filter(|(_, t)| t.total() > 0)
        .map(|(n, t)| (n.to_string(), t)),
    );
    TokenView {
        rows,
        total: s.hub_tokens(),
        history: &h.token_history,
        created_at: s.created_at,
        elapsed: now.saturating_sub(s.created_at),
    }
}

// ---- subagent view ----

/// The read-only transcript of a subagent, anchored at its end.
pub fn draw_agent_view(f: &mut Frame, app: &App, v: &AgentView) {
    let (w, h) = agent_view_size(app.term_size);
    let hint = if v.up > 0 {
        format!("↑ {} · G follows · q closes", v.up)
    } else {
        "k scrolls up · q closes".into()
    };
    let name = truncate(
        &v.title,
        (w as usize).saturating_sub(hint.chars().count() + 8),
    );
    let inner = popup(f, &format!("{name}  ({hint})"), w, h);
    fill_bg(f, inner);
    if v.rows.is_empty() {
        let text = if v.loading() {
            "Reading the transcript…"
        } else {
            "Nothing written yet"
        };
        f.render_widget(Line::from(Span::styled(text, theme::muted())), inner);
        return;
    }
    let end = v.rows.len() - v.up.min(v.rows.len());
    let start = end.saturating_sub(inner.height as usize);
    let lines: Vec<Line> = v.rows[start..end]
        .iter()
        .map(|(kind, l)| {
            let style = match kind {
                '>' => Style::default().fg(theme::AMBER),
                '·' => theme::muted(),
                '✕' => Style::default().fg(theme::CORAL),
                _ => theme::text(),
            };
            Line::from(Span::styled(l.clone(), style))
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::hub::tests::{hub_state, subagent};
    use crate::app::tests::app_with;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn render(name: &str, app: &mut App, w: u16, h: u16) -> String {
        app.set_term_size(w, h);
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| crate::ui::draw(f, app)).unwrap();
        let buf = t.backend().buffer().clone();
        let mut s = String::new();
        for y in 0..h {
            for x in 0..w {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        if std::env::var_os("MIMIR_DUMP_RENDER").is_some() {
            println!("===== {name} {w}x{h} =====\n{s}");
        }
        s
    }

    fn press(app: &mut App, c: KeyCode) {
        app.handle_key(KeyEvent::new(c, KeyModifiers::NONE));
    }

    #[track_caller]
    fn has(s: &str, needles: &[&str]) {
        for n in needles {
            assert!(s.contains(n), "missing {n:?} in\n{s}");
        }
    }

    fn full() -> App {
        let now = now_secs();
        app_with(hub_state(vec![
            subagent(1, SubagentState::Running, now),
            subagent(2, SubagentState::Finished, now),
        ]))
    }

    #[test]
    fn full_hub() {
        let mut app = full();
        let s = render("hub", &mut app, 160, 50);
        has(
            &s,
            &[
                "⬡ kb frontend",
                "2 children",
                "tokens",
                "Migrating the editor",
                "(2m ago)",
                "waiting on you",
                "◆ Which search backend?",
                "● Editor migration",
                "✓ Upgrade React",
                "1 result waiting, held: orchestrator busy",
                "orchestrator",
                "$ mimir hub list",
                "112k context",
                "editor",
                "opus high",
                "⎇ mimir/editor-port",
                "Edit src/editor.tsx",
                "reported",
                "✓ Two backends fit; Meili",
                "Look into module 1",
                "built-in, read-only",
                "2 finished",
                "react-upgrade",
                "Tokens",
                "built-in",
                "closed",
                "cache",
                "Activity",
                "started editor",
                // The sidebar: marker and open children.
                "⬡2 kb frontend",
            ],
        );
        // The rows of the token panel add up to the header's total.
        let st = app.state.session("h1").unwrap();
        let v = token_view(st, st.hub.as_ref().unwrap(), now_secs());
        let sum: u64 = v.rows.iter().map(|(_, t)| t.total()).sum();
        assert_eq!(sum, v.total.total());

        press(&mut app, KeyCode::Char('L'));
        let s = render("hub log", &mut app, 160, 50);
        has(&s, &["turned this session into a hub", "j/k scroll"]);
        assert!(!s.contains("$ mimir hub list"), "{s}");
    }

    #[test]
    fn empty_hub() {
        let mut st = hub_state(vec![]);
        let s = st.sessions.last_mut().unwrap();
        s.panes.truncate(1);
        s.panes[0].tokens.clear();
        s.panes[0].status = Status::Idle;
        s.hub = Some(Hub::new("h1-p1".into()));
        let mut app = app_with(st);
        for (w, h) in [(120, 40), (80, 24)] {
            let s = render("empty hub", &mut app, w, h);
            has(
                &s,
                &[
                    "0 children",
                    "No status reported yet",
                    "orchestrator",
                    "idle",
                    "Nothing yet.",
                ],
            );
            assert!(!s.contains("Tokens"), "{s}");
        }
    }

    #[test]
    fn small_terminal() {
        let mut app = full();
        let s = render("small hub", &mut app, 80, 24);
        has(
            &s,
            &[
                "kb frontend",
                "waiting on you",
                "1 result waiting",
                "orchestrator",
                "editor",
                "search-research",
                "Look into module 1",
                "2 finished",
                "Activity",
            ],
        );
        // Every card can be brought into view.
        for name in [
            "editor",
            "search-research",
            "Look into module 1",
            "Look into module 2",
            "react-upgrade",
        ] {
            press(&mut app, KeyCode::Tab);
            let s = render(name, &mut app, 80, 24);
            has(&s, &[name, "Activity"]);
        }
        // Nothing panics when there is hardly any room.
        for (w, h) in [(60, 12), (40, 8), (24, 5), (10, 3)] {
            render("tiny", &mut app, w, h);
        }
    }

    #[test]
    fn many_subagents() {
        let now = now_secs();
        let mut v: Vec<_> = (0..100)
            .map(|i| subagent(i, SubagentState::Finished, now))
            .collect();
        v.extend((100..130).map(|i| subagent(i, SubagentState::Running, now)));
        let mut app = app_with(hub_state(v));
        for (w, h) in [(160, 50), (80, 24)] {
            let s = render("many subagents", &mut app, w, h);
            has(&s, &["orchestrator", "101 finished", "Activity"]);
            app.hub_ui.clear();
            for _ in 0..20 {
                press(&mut app, KeyCode::Tab); // 2 children, then the 18th running one
            }
            let s = render("a running one", &mut app, w, h);
            has(&s, &["Look into module 117", "101 finished"]);
            for _ in 0..40 {
                press(&mut app, KeyCode::Tab);
            }
            // 1 orchestrator + 2 children + 30 running: the 28th finished one, newest first.
            let s = render("a finished one", &mut app, w, h);
            has(&s, &["Look into module 72", "101 finished"]);
            app.hub_ui.clear();
        }
    }

    #[test]
    fn subagent_view() {
        let mut app = full();
        press(&mut app, KeyCode::Char('4'));
        press(&mut app, KeyCode::Char('4'));
        let s = render("subagent", &mut app, 100, 30);
        has(
            &s,
            &[
                "Look into module 1 · built-in, read-only",
                "Reading the transcript…",
            ],
        );
        app.handle_server(crate::protocol::ServerMsg::SubagentText {
            session_id: "h1".into(),
            agent_id: "a1".into(),
            from: 0,
            offset: 10,
            lines: (0..60).map(|i| format!("· Read file {i}")).collect(),
        });
        let s = render("subagent text", &mut app, 100, 30);
        has(&s, &["· Read file 59"]);
        assert!(!s.contains("Read file 10"), "{s}");
        press(&mut app, KeyCode::Char('g'));
        let s = render("subagent top", &mut app, 100, 30);
        has(&s, &["· Read file 0 ", "G follows"]);
    }

    #[test]
    fn attached_pane_says_how_to_get_back() {
        let mut app = full();
        press(&mut app, KeyCode::Char('O'));
        app.notice = None;
        let s = render("hub pane", &mut app, 140, 40);
        has(&s, &["⬡ kb frontend (Esc back to the hub)"]);
        assert!(!s.contains("Migrating the editor"), "{s}");
    }
}
