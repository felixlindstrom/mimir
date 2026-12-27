//! Rendering. Everything here reads `App` and draws; no state changes.

pub mod board;
pub mod common;
pub mod gate;
pub mod hub;
pub mod intake;
pub mod run;
pub mod run_tokens;
pub mod screen;
pub mod settings;
pub mod usage;

use super::app::{
    App, Modal, Mode, NewField, NewKind, NewModal, NewPage, NoteKind, Screen, pane_label,
};
use super::keymap::{Action, Ctx};
use super::palette::Palette;
use super::sidebar::Row;
use super::widgets::{BranchChooser, Picker, TextArea, TextInput};
use crate::factory::Run;
use crate::git::Branch;
use crate::model::{RecentRef, Session, Status};
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

/// Default sidebar width (text columns, without the separator).
pub const SIDEBAR_WIDTH: u16 = 32;
/// Narrowest the sidebar can be resized to.
pub const SIDEBAR_MIN_WIDTH: u16 = 20;

/// Clamp a sidebar width so the right side keeps at least 20 columns of a
/// `total_cols` wide terminal; never below `SIDEBAR_MIN_WIDTH`.
pub fn clamp_sidebar_width(width: u16, total_cols: u16) -> u16 {
    let max = total_cols.saturating_sub(21).max(SIDEBAR_MIN_WIDTH);
    width.clamp(SIDEBAR_MIN_WIDTH, max)
}

/// Height of the pane tab bar: the label row, a full padding row above (the selected tab's
/// pill is flush with the top edge) and half a row of padding below, drawn as ▀.
pub const TAB_ROWS: u16 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Areas {
    pub sidebar: Option<Rect>,
    pub tabs: Rect,
    pub header: Rect,
    pub term: Rect,
    pub status: Rect,
}

impl Areas {
    /// Where screens without panes are drawn: everything from the tabs down.
    pub fn page(&self) -> Rect {
        Rect {
            y: self.tabs.y,
            height: self.term.bottom().saturating_sub(self.tabs.y),
            ..self.term
        }
    }
}

/// Screen layout; also used to compute the PTY size. `sidebar_width` is the
/// sidebar's text width (None = hidden); it is clamped to the terminal width.
pub fn layout(area: Rect, sidebar_width: Option<u16>) -> Areas {
    let [main, status] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
    let width = sidebar_width.map(|w| clamp_sidebar_width(w, main.width));
    let (sidebar, right) = match width {
        Some(w) if main.width > w + 20 => {
            // Sidebar text plus a one-column separator.
            let [s, r] =
                Layout::horizontal([Constraint::Length(w + 1), Constraint::Min(1)]).areas(main);
            (Some(s), r)
        }
        _ => (None, main),
    };
    let [tabs, header, term] = Layout::vertical([
        Constraint::Length(TAB_ROWS),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(right);
    Areas {
        sidebar,
        tabs,
        header,
        term,
        status,
    }
}

/// Token count without decimals below a million: 950, 12k, 1.2M.
pub fn fmt_tokens_short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..999_500 => format!("{}k", (n + 500) / 1_000),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else if max == 0 {
        String::new()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

/// A full-width rule header: `── title ─────`, title bold in `color`, rule dim.
fn rule_header(head: String, color: Color, w: usize) -> Line<'static> {
    let used = 2 + 3 + head.chars().count() + 1;
    Line::from(vec![
        Span::raw("  "),
        Span::styled("── ", theme::dim()),
        Span::styled(head, theme::bold(color)),
        Span::raw(" "),
        Span::styled("─".repeat(w.saturating_sub(used)), theme::dim()),
    ])
}

/// Spans of a run's sidebar row (also used for its "Needs you" / "Recent" copies), and the
/// selection accent when it needs you. `inbox` shows why it needs you instead of its stage.
fn run_row(r: &Run, inbox: bool, w: usize, frame: u64) -> (Vec<Span<'static>>, Option<Color>) {
    let reason = crate::runs::attention_reason(r);
    let label = if inbox || (r.stuck() && !reason.is_empty()) {
        reason
    } else {
        r.label()
    };
    let (glyph, color) = theme::run_dot(r, frame);
    let used = 2 + 2 + label.chars().count() + 1;
    let title = truncate(&r.title, w.saturating_sub(used));
    let pad = w.saturating_sub(used + title.chars().count());
    let title_style = if r.is_closed() {
        Style::default()
            .fg(theme::DIM)
            .add_modifier(Modifier::ITALIC)
    } else {
        theme::text()
    };
    let spans = vec![
        Span::styled(glyph, Style::default().fg(color)),
        Span::raw(" "),
        Span::styled(title, title_style),
        Span::raw(" ".repeat(pad)),
        Span::styled(
            label.to_string(),
            Style::default().fg(if r.needs_you() {
                theme::alert_color(r)
            } else {
                theme::MUTED
            }),
        ),
        Span::raw(" "),
    ];
    (spans, r.needs_you().then(|| theme::alert_color(r)))
}

/// Spans of a manual session's sidebar row (also used for its "Recent" copy), and the
/// selection accent when it waits for input.
fn session_row(s: &Session, w: usize, frame: u64) -> (Vec<Span<'static>>, Option<Color>) {
    let st = s.status();
    let (glyph, glyph_style) = theme::status_dot(st, frame);
    let used = 2 + 2;
    // Context size, right-aligned (dropped when the sidebar is too narrow).
    let ctx = s.context_tokens().map(fmt_tokens_short).unwrap_or_default();
    let ctx = if w >= used + ctx.chars().count() + 6 {
        ctx
    } else {
        String::new()
    };
    let ctx_w = if ctx.is_empty() {
        0
    } else {
        ctx.chars().count() + 1
    };
    // Hubs: a marker with the number of open children.
    let hub = s.hub.as_ref().map(|h| match h.open_children().count() {
        0 => format!("{} ", hub::GLYPH),
        n => format!("{}{n} ", hub::GLYPH),
    });
    let used = used + hub.as_ref().map_or(0, |h| h.chars().count());
    let title = truncate(&s.title, w.saturating_sub(used + ctx_w));
    let pad = w.saturating_sub(used + title.chars().count() + ctx.chars().count());
    let title_style = if s.archived {
        Style::default()
            .fg(theme::DIM)
            .add_modifier(Modifier::ITALIC)
    } else {
        theme::text()
    };
    let mut spans = vec![Span::styled(glyph, glyph_style), Span::raw(" ")];
    if let Some(h) = hub {
        let color = if s.archived { theme::DIM } else { hub::COLOR };
        spans.push(Span::styled(h, Style::default().fg(color)));
    }
    spans.extend([
        Span::styled(title, title_style),
        Span::raw(" ".repeat(if ctx.is_empty() { 0 } else { pad })),
        Span::styled(ctx, theme::dim()),
    ]);
    (spans, (st == Status::Waiting).then_some(theme::RED))
}

/// Lines of the sidebar, and the index of the selected line. Rows are separated into
/// groups by blank spacer lines (and a blank line on top) so things can breathe; every
/// row has a 2-column gutter whose first cell carries the selection accent bar.
pub fn sidebar_lines(app: &App, width: u16) -> (Vec<Line<'static>>, Option<usize>) {
    let rows = app.rows();
    let w = width as usize;
    let frame = app.frame;
    let mut sel_idx = None;
    let mut lines: Vec<Line<'static>> = vec![Line::from("")];
    for row in rows.iter() {
        let is_header = matches!(row, Row::Group { .. } | Row::Project { .. });
        if is_header && lines.len() > 1 {
            lines.push(Line::from(""));
        }
        let selected = row.sel().is_some() && app.sel == row.sel();
        // Accent colour of the selection bar (amber when the run needs you).
        let mut accent = theme::BLUE;
        let mut spans: Vec<Span<'static>> = match row {
            Row::Usage => {
                let mut v = vec![Span::styled("◔ Usage", theme::bold(theme::TEXT))];
                let claude = app.state.usage_for("claude");
                match usage::claude_summary(&app.state) {
                    Some((text, max)) => v.push(Span::styled(
                        format!("  {text}"),
                        Style::default().fg(usage::pct_color(max)),
                    )),
                    None if claude.is_some_and(|u| u.error.is_some()) => v.push(Span::styled(
                        "  unavailable",
                        Style::default().fg(theme::CORAL),
                    )),
                    None => v.push(Span::styled("  …", theme::dim())),
                }
                v
            }
            Row::Board => {
                let view = board::VIEW_NAMES
                    .get(app.factory.view.saturating_sub(1) as usize)
                    .unwrap_or(&"pipeline");
                let n = app.state.runs.iter().filter(|r| !r.is_closed()).count();
                vec![
                    Span::styled("▦ Board", theme::bold(theme::TEXT)),
                    Span::styled(format!("  {n} active · {view}"), theme::muted()),
                ]
            }
            Row::Group { title, count } => {
                // "Needs you" pulses; "Recent" is a quiet shortcut list.
                let color = if title == "Recent" {
                    theme::MUTED
                } else {
                    theme::pulse(frame)
                };
                rule_header(format!("{title} ({count})"), color, w)
                    .spans
                    .split_off(1)
            }
            Row::Inbox { run_id }
            | Row::Run { id: run_id, .. }
            | Row::Recent {
                item: RecentRef::Run(run_id),
            } => {
                let Some(r) = app.state.run(run_id) else {
                    continue;
                };
                let (spans, alert) = run_row(r, matches!(row, Row::Inbox { .. }), w, frame);
                accent = alert.unwrap_or(accent);
                spans
            }
            Row::Project {
                name,
                count,
                collapsed,
                ..
            } => {
                let marker = if *collapsed { " ▸" } else { "" };
                let head = format!("{} ({count}){marker}", truncate(name, w.saturating_sub(14)));
                rule_header(head, theme::MUTED, w).spans.split_off(1)
            }
            Row::Session { id, .. }
            | Row::Recent {
                item: RecentRef::Session(id),
            } => {
                let Some(s) = app.state.session(id) else {
                    continue;
                };
                let (spans, alert) = session_row(s, w, frame);
                accent = alert.unwrap_or(accent);
                spans
            }
        };
        // Once the keys have moved elsewhere, the selected row steps back.
        let away = app.sidebar_away();
        let mut gutter = vec![Span::raw(" "), Span::raw(" ")];
        if selected && away {
            sel_idx = Some(lines.len());
            gutter[0] = Span::styled(theme::ACCENT_BAR, theme::dim());
            let mut line = Line::from([gutter, spans].concat());
            line = line.style(Style::default().bg(theme::RAISED));
            lines.push(line);
            continue;
        }
        if selected {
            sel_idx = Some(lines.len());
            gutter[0] = Span::styled(theme::ACCENT_BAR, Style::default().fg(accent));
            // Make the title stand out: bold everything that isn't dim.
            for sp in spans.iter_mut() {
                sp.style = sp.style.add_modifier(Modifier::BOLD);
            }
        }
        gutter.append(&mut spans);
        let mut line = Line::from(gutter);
        if selected {
            line = line.style(Style::default().bg(theme::SELECTED_BG));
        }
        lines.push(line);
    }
    if lines.len() == 1 {
        lines.clear();
    }
    (lines, sel_idx)
}

fn draw_sidebar(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::RIGHT)
        // Highlight the separator while it is being dragged.
        .border_style(Style::default().fg(if app.sidebar_drag {
            theme::BLUE
        } else {
            theme::BORDER
        }))
        .style(Style::default().bg(theme::SIDEBAR));
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Footer: worker slots in use, under a dim rule.
    let inner = if inner.height > 6 {
        let foot = Rect {
            y: inner.bottom() - 1,
            height: 1,
            ..inner
        };
        let rule = Rect {
            y: inner.bottom() - 2,
            height: 1,
            ..inner
        };
        f.render_widget(
            Line::from(Span::styled("─".repeat(inner.width as usize), theme::dim())),
            rule,
        );
        let busy = app.state.busy_slots();
        let slots = app.worker_slots();
        let color = if busy >= slots && slots > 0 {
            theme::AMBER
        } else {
            theme::MUTED
        };
        let palette = common::key_of(app, Action::Palette);
        f.render_widget(
            Line::from(vec![
                Span::styled(
                    format!("  workers {busy}/{slots}"),
                    Style::default().fg(color),
                ),
                Span::styled(format!("   {palette} search"), theme::dim()),
            ]),
            foot,
        );
        Rect {
            height: inner.height - 2,
            ..inner
        }
    } else {
        inner
    };
    let (mut lines, sel) = sidebar_lines(app, inner.width);
    // Only the usage row: show it, then the empty-state hint.
    if app.rows().iter().all(|r| matches!(r, Row::Usage)) {
        lines.extend([
            Line::from(""),
            Line::from(Span::styled(
                if app.state.projects.is_empty() {
                    "  No projects yet."
                } else {
                    "  No sessions yet."
                },
                theme::muted(),
            )),
            Line::from(""),
            Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    format!(" {} ", common::key_of(app, Action::New)),
                    theme::kbd(),
                ),
                Span::styled("  new session", theme::dim()),
            ]),
        ]);
    }
    // Keep the selection in view.
    let h = inner.height as usize;
    let offset = match sel {
        Some(i) if i >= h => i + 1 - h,
        _ => 0,
    };
    let lines: Vec<Line> = lines.into_iter().skip(offset).collect();
    for (y, line) in (inner.y..).zip(lines.into_iter().take(h)) {
        let r = Rect::new(inner.x, y, inner.width, 1);
        let bg = line.style.bg;
        if let Some(bg) = bg {
            f.buffer_mut().set_style(r, Style::default().bg(bg));
        }
        f.render_widget(line, r);
    }
    if app.sidebar_away() {
        dim_sidebar(f, app, area);
    }
}

/// Fade the sidebar's foregrounds toward its background: the keys are somewhere else.
fn dim_sidebar(f: &mut Frame, app: &App, mut area: Rect) {
    // A separator being dragged keeps its highlight.
    if app.sidebar_drag {
        area.width = area.width.saturating_sub(1);
    }
    let buf = f.buffer_mut();
    let area = area.intersection(buf.area);
    for pos in area.positions() {
        let cell = &mut buf[pos];
        // `mix` leaves non-RGB colours (including Reset) as they are below the midpoint.
        cell.fg = theme::mix(cell.fg, theme::SIDEBAR, theme::SIDEBAR_AWAY_DIM);
    }
}

fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    f.buffer_mut()
        .set_style(area, Style::default().bg(theme::SIDEBAR));
    // Labels sit on the middle row; the rows above and below are padding.
    let mid = Rect {
        y: area.y + area.height / 2,
        height: area.height.min(1),
        ..area
    };
    let Some(s) = app.view_session() else {
        f.render_widget(
            Line::from(Span::styled(" mimir ", theme::bold(theme::BLUE))),
            mid,
        );
        return;
    };
    let active = app.active_pane_index(s);
    let mut spans = vec![];
    for (i, p) in s.panes.iter().enumerate() {
        let (glyph, dot_style) = theme::status_dot(p.status, app.frame);
        if i == active {
            let bg = Style::default().bg(theme::SELECTED_BG);
            spans.push(Span::styled(
                theme::ACCENT_BAR,
                Style::default().fg(theme::BLUE).bg(theme::SELECTED_BG),
            ));
            // Two cells of padding on each side inside the pill (the accent bar is one).
            spans.push(Span::styled(
                format!(" {}:{} ", i + 1, pane_label(p)),
                theme::bold(theme::TEXT).bg(theme::SELECTED_BG),
            ));
            spans.push(Span::styled(format!("{glyph}  "), dot_style.patch(bg)));
        } else {
            spans.push(Span::styled(
                format!("  {}:{} ", i + 1, pane_label(p)),
                theme::muted(),
            ));
            spans.push(Span::styled(format!("{glyph}  "), dot_style));
        }
        spans.push(Span::styled(" ", theme::dim()));
    }
    if s.panes.is_empty() {
        spans.push(Span::styled(" (no panes — t to add one)", theme::dim()));
    }
    // Padding: the row above the labels is a full row of each span's background, so the
    // selected tab's pill starts flush at the top edge; the row below gets half blocks (▀)
    // for half a row of padding without a full row's height. The accent bar stays on the
    // label row: a cell holds only two colours, so carrying it into a half-block row
    // would leave a notch of bar colour beside it.
    let pad = |above: bool| {
        Line::from(
            spans
                .iter()
                .map(|sp| match sp.style.bg {
                    Some(bg) if above => {
                        Span::styled(" ".repeat(sp.width()), Style::default().bg(bg))
                    }
                    Some(bg) => Span::styled(
                        "▀".repeat(sp.width()),
                        Style::default().fg(bg).bg(theme::SIDEBAR),
                    ),
                    None => Span::raw(" ".repeat(sp.width())),
                })
                .collect::<Vec<_>>(),
        )
    };
    if mid.y > area.y {
        f.render_widget(
            pad(true),
            Rect {
                y: mid.y - 1,
                ..mid
            },
        );
    }
    if mid.y + 1 < area.bottom() {
        f.render_widget(
            pad(false),
            Rect {
                y: mid.y + 1,
                ..mid
            },
        );
    }
    f.render_widget(Line::from(spans), mid);
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let Some(s) = app.view_session() else {
        f.render_widget(Line::from(""), area);
        return;
    };
    let proj = app
        .state
        .project(&s.project_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "?".into());
    let mut spans = vec![];
    if let (Some(r), Some(_)) = (app.selected_run(), &app.run_pane) {
        // A run pane: say which run and how to get back.
        spans.push(Span::raw(" "));
        spans.push(common::short_id(r));
        spans.push(Span::styled(
            format!(" {} ", r.title),
            theme::bold(theme::TEXT),
        ));
        spans.push(Span::styled(
            format!("({} back to the run)", common::key_of(app, Action::Back)),
            theme::muted(),
        ));
        spans.push(Span::styled(" / ", theme::dim()));
    } else if app.run_pane.is_some() {
        spans.extend([
            Span::styled(format!(" {} ", hub::GLYPH), Style::default().fg(hub::COLOR)),
            Span::styled(format!("{} ", s.title), theme::bold(theme::TEXT)),
            Span::styled(
                format!("({} back to the hub)", common::key_of(app, Action::Back)),
                theme::muted(),
            ),
            Span::styled(" / ", theme::dim()),
        ]);
    }
    spans.extend([
        Span::styled(format!(" {proj}"), theme::bold(theme::BLUE)),
        Span::styled(" / ", theme::dim()),
    ]);
    match &s.worktree {
        Some(w) => spans.push(Span::styled(
            format!("⎇ {} (worktree)", w.branch),
            Style::default().fg(theme::GREEN),
        )),
        None => spans.push(Span::styled("project dir", theme::dim())),
    }
    if let Some(t) = app.active_pane().and_then(|p| p.context_tokens) {
        spans.push(Span::styled(
            format!(" / {} context", fmt_tokens_short(t)),
            theme::dim(),
        ));
    }
    if s.archived {
        spans.push(Span::styled(" [archived]", theme::dim()));
    }
    if app.scroll > 0 {
        spans.push(Span::styled(
            format!("  ↑ scrollback {}", app.scroll),
            Style::default().fg(theme::AMBER),
        ));
    }
    let line = Line::from(spans).style(
        Style::default()
            .add_modifier(Modifier::UNDERLINED)
            .underline_color(theme::BORDER),
    );
    f.render_widget(line, area);
}

fn draw_term(f: &mut Frame, app: &App, area: Rect) {
    if app.attached.is_none() {
        let k = |a| common::key_of(app, a);
        let msg = if app.selected_session().is_some() {
            "This session has no panes. Press t to add one.".to_string()
        } else if app.state.projects.is_empty() {
            format!(
                "Welcome to mimir. Press {} for a new session, {} for help.",
                k(Action::New),
                k(Action::Help)
            )
        } else {
            format!(
                "Nothing selected. {} new session, {} board, {} help.",
                k(Action::New),
                k(Action::GotoBoard),
                k(Action::Help)
            )
        };
        draw_welcome(
            f,
            area,
            &msg,
            app.state.projects.is_empty() || app.selected_session().is_none(),
        );
        return;
    }
    screen::render_screen(
        app.parser.screen(),
        area,
        f.buffer_mut(),
        app.selection.map(|s| s.bounds()),
    );
    if app.mode == Mode::Insert
        && app.modal.is_none()
        && let Some(pos) = screen::cursor(app.parser.screen(), area)
    {
        f.set_cursor_position(pos);
    }
}

/// Local wall-clock time as `HH:MM`.
fn clock_hhmm() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    // SAFETY: localtime_r only writes into the zeroed `tm` we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

/// The status bar: a mode chip, a context segment, key hints, and on the right the
/// needs-you count, worker slots and the clock.
fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    f.buffer_mut()
        .set_style(area, Style::default().bg(theme::SIDEBAR));
    let (mode, color) = match app.mode {
        Mode::Normal => (" NORMAL ", theme::BLUE),
        Mode::Insert => (" INSERT ", theme::GREEN),
    };
    let mut left = vec![Span::styled(mode, theme::bold(theme::BG).bg(color))];
    // Context segment: where you are.
    let ctx = match (app.screen(), app.selected_run(), app.view_session()) {
        (Screen::Board, _, _) => Some(" ▦ board ".to_string()),
        (Screen::Usage, _, _) => Some(" ◔ usage ".to_string()),
        (Screen::Settings, _, _) => Some(" ⚙ settings ".to_string()),
        (_, Some(r), _) => Some(format!(" {} · {} ", r.short_id(), r.label())),
        (_, None, Some(s)) => {
            let proj = app
                .state
                .project(&s.project_id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "?".into());
            Some(match &s.worktree {
                Some(w) => format!(" {proj} ⎇ {} ", w.branch),
                None => format!(" {proj} "),
            })
        }
        _ => None,
    };
    if let Some(ctx) = ctx {
        left.push(Span::styled(
            ctx,
            Style::default().fg(theme::TEXT).bg(theme::RAISED),
        ));
    }
    left.push(Span::raw(" "));

    let needs = app.state.runs_needing_you().len();
    let mut right = vec![];
    if needs > 0 {
        right.push(Span::styled(
            format!(" ◆ {needs} "),
            theme::bold(theme::pulse(app.frame)),
        ));
    }
    if !app.state.runs.is_empty() {
        right.push(Span::styled(
            format!(
                " workers {}/{} ",
                app.state.busy_slots(),
                app.worker_slots()
            ),
            theme::muted(),
        ));
    }
    if let Some((text, max)) = usage::claude_summary(&app.state) {
        right.push(Span::styled(
            format!(" {text} "),
            Style::default().fg(usage::pct_color(max)),
        ));
    }
    right.push(Span::styled(
        format!(" {} ", clock_hhmm()),
        Style::default().fg(theme::TEXT).bg(theme::RAISED),
    ));

    let hint = match app.mode {
        Mode::Insert => format!("{} → normal mode", app.leader),
        Mode::Normal if !app.pending_keys.is_empty() => {
            format!("{} …", super::keymap::seq_to_string(&app.pending_keys))
        }
        Mode::Normal => footer_hint(app),
    };
    let width = |v: &[Span]| v.iter().map(|s| s.content.chars().count()).sum::<usize>();
    let room = (area.width as usize).saturating_sub(width(&left) + width(&right) + 1);
    let hint = truncate(&hint, room);
    let pad = room.saturating_sub(hint.chars().count()) + 1;
    let pending = app.mode == Mode::Normal && !app.pending_keys.is_empty();
    left.push(Span::styled(
        hint,
        if pending {
            Style::default().fg(theme::AMBER)
        } else {
            theme::dim()
        },
    ));
    left.push(Span::raw(" ".repeat(pad)));
    left.extend(right);
    f.render_widget(Line::from(left), area);
}

/// The notice as a toast in the top-right corner of `area`, with a coloured edge. It
/// fades out over the last moments of its lifetime.
fn draw_toast(f: &mut Frame, app: &App, area: Rect) {
    let (Some(n), Some(ttl)) = (&app.notice, app.notice_ttl()) else {
        return;
    };
    let left = ttl.saturating_sub(n.at.elapsed()).as_millis() as f32;
    let fade = (1.0 - left / 400.0).clamp(0.0, 1.0);
    let edge = if n.error { theme::CORAL } else { theme::AMBER };
    let (edge, text_c, bg) = (
        theme::mix(edge, theme::BG, fade),
        theme::mix(theme::TEXT, theme::BG, fade),
        theme::mix(theme::RAISED, theme::BG, fade),
    );
    let max_w = area.width.saturating_sub(4) as usize;
    if max_w < 12 || area.height < 4 {
        return;
    }
    let text = truncate(&n.text, max_w.saturating_sub(4).min(70));
    let w = (text.chars().count() + 4) as u16;
    let r = Rect::new(area.right().saturating_sub(w + 2), area.y + 1, w, 3);
    shadow(f, r);
    f.render_widget(Clear, r);
    f.buffer_mut()
        .set_style(r, Style::default().bg(bg).fg(text_c));
    for dy in 0..r.height {
        f.render_widget(
            Line::from(Span::styled(theme::ACCENT_BAR, Style::default().fg(edge))),
            Rect {
                y: r.y + dy,
                height: 1,
                width: 1,
                ..r
            },
        );
    }
    f.render_widget(
        Line::from(Span::styled(text, Style::default().fg(text_c))),
        Rect::new(r.x + 2, r.y + 1, w - 2, 1),
    );
}

/// Darken the cells one to the right of and one below `r` (a drop shadow).
fn shadow(f: &mut Frame, r: Rect) {
    let full = f.area();
    let style = Style::default().bg(theme::SHADOW).fg(theme::DIM);
    let right = Rect::new(r.right(), r.y + 1, 1, r.height).intersection(full);
    let below = Rect::new(r.x + 1, r.bottom(), r.width, 1).intersection(full);
    f.buffer_mut().set_style(right, style);
    f.buffer_mut().set_style(below, style);
}

const WORDMARK: [&str; 3] = [
    "█▄ ▄█ █ █▄ ▄█ █ █▀▀▄",
    "█ ▀ █ █ █ ▀ █ █ █▀▀▄",
    "▀   ▀ ▀ ▀   ▀ ▀ ▀  ▀",
];

/// The empty-state screen: a gradient wordmark (when `logo` and there's room) and a hint.
fn draw_welcome(f: &mut Frame, area: Rect, msg: &str, logo: bool) {
    let inner = area.inner(ratatui::layout::Margin::new(2, 1));
    let mark_w = WORDMARK[0].chars().count() as u16;
    if !logo || inner.height < 8 || inner.width < mark_w + 2 {
        let p = Paragraph::new(msg.to_string())
            .style(theme::muted())
            .wrap(Wrap { trim: true });
        f.render_widget(p, inner);
        return;
    }
    let top = inner.y + inner.height.saturating_sub(7) / 3;
    let x = inner.x + (inner.width - mark_w) / 2;
    for (dy, row) in WORDMARK.iter().enumerate() {
        let n = row.chars().count().max(2) - 1;
        let spans: Vec<Span> = row
            .chars()
            .enumerate()
            .map(|(i, c)| {
                let t = i as f32 / n as f32;
                Span::styled(
                    c.to_string(),
                    theme::bold(theme::mix(theme::BLUE, theme::PURPLE, t)),
                )
            })
            .collect();
        f.render_widget(Line::from(spans), Rect::new(x, top + dy as u16, mark_w, 1));
    }
    let tag = "agents at the well";
    let tx = inner.x + inner.width.saturating_sub(tag.chars().count() as u16) / 2;
    f.render_widget(
        Line::from(Span::styled(tag, theme::dim())),
        Rect::new(tx, top + 4, tag.chars().count() as u16, 1),
    );
    let body = Rect {
        y: top + 6,
        height: inner.bottom().saturating_sub(top + 6),
        ..inner
    };
    let p = Paragraph::new(msg.to_string())
        .style(theme::muted())
        .alignment(ratatui::layout::Alignment::Center)
        .wrap(Wrap { trim: true });
    f.render_widget(p, body);
}

/// The status-line footer for the current screen, built from the keymap.
pub fn footer_hint(app: &App) -> String {
    let k = |a: Action| common::key_of(app, a);
    let screen = app.screen();
    if screen == Screen::Pane && app.run_pane.is_none() {
        return format!(
            "{} insert · {} new · {} pane · {} palette · {} next · {} help · {} detach",
            k(Action::Focus),
            k(Action::New),
            k(Action::NewPane),
            k(Action::Palette),
            k(Action::NextWaiting),
            k(Action::Help),
            k(Action::Quit)
        );
    }
    if screen == Screen::Pane {
        let home = if app.selected_run().is_some() {
            "run"
        } else {
            "hub"
        };
        let insert = if app.watch_only() {
            "watch only".to_string()
        } else {
            format!("{} insert", k(Action::Focus))
        };
        return format!(
            "{insert} · {} back to the {home} · h/l 1-9 panes · {} help",
            k(Action::Back),
            k(Action::Help)
        );
    }
    if screen == Screen::Settings && app.settings.editing.is_some() {
        return format!("enter save · esc/{} cancel", app.leader);
    }
    if screen == Screen::Board {
        let views = format!("{}/{}", k(Action::BoardPrevView), k(Action::BoardNextView));
        let enter = k(Action::BoardOpen);
        let back = k(Action::Back);
        return match app.board.focus {
            crate::app::BoardFocus::Sidebar => format!(
                "{views} switch view · {enter} into the board · {} palette · {} next · {} help",
                k(Action::Palette),
                k(Action::NextWaiting),
                k(Action::Help)
            ),
            crate::app::BoardFocus::Content => format!(
                "hjkl move · {enter} open run · 1-4 views · {} filter · {}/{} zoom/slots · {back}/{} back",
                k(Action::BoardFilter),
                k(Action::BoardLess),
                k(Action::BoardMore),
                app.leader
            ),
        };
    }
    if app.page_focused() {
        let enter = if screen == Screen::Hub {
            k(Action::HubOpen)
        } else {
            k(Action::RunAttach)
        };
        let back = format!("{}/{} back", k(Action::Back), app.leader);
        return if screen == Screen::Hub {
            format!(
                "hjkl move · {enter} open · {} close child · {} diff · {} log · {back}",
                k(Action::HubCloseChild),
                k(Action::HubDiff),
                k(Action::HubLog)
            )
        } else {
            format!(
                "h/l worker · j/k finding · {enter} attach · {} answer · {} message · {back}",
                k(Action::RunAnswer),
                k(Action::RunMessage)
            )
        };
    }
    let ctx = screen.ctx();
    let mut parts: Vec<String> = vec![];
    let mut seen_family = vec![];
    // The keys that move into the page come first, so that they aren't cut off.
    match screen {
        Screen::Hub => parts.push(format!("{} into cards", k(Action::HubRight))),
        Screen::Run => parts.push(format!("{} into page", k(Action::RunNextWorker))),
        _ => {}
    }
    for a in app.keymap.actions_in(ctx) {
        if a.short().is_empty() {
            continue;
        }
        if let Some((_, keys, _)) = a.family() {
            if seen_family.contains(&keys) {
                continue;
            }
            seen_family.push(keys);
            parts.push(format!("{keys} {}", a.short()));
            continue;
        }
        if matches!(
            a,
            Action::BoardRight
                | Action::BoardMore
                | Action::BoardPrevView
                | Action::RunPrevFinding
                | Action::IntakePrev
                | Action::HubPrev
                | Action::HubLeft
                | Action::HubRight
                | Action::RunPrevWorker
                | Action::RunNextWorker
        ) {
            continue;
        }
        parts.push(format!("{} {}", k(a), a.short()));
    }
    for a in [
        Action::NextWaiting,
        Action::Palette,
        Action::Back,
        Action::Help,
    ] {
        parts.push(format!("{} {}", k(a), a.short()));
    }
    parts.join(" · ")
}

pub fn draw(f: &mut Frame, app: &App) {
    let a = layout(f.area(), app.show_sidebar.then_some(app.sidebar_width));
    if let Some(s) = a.sidebar {
        draw_sidebar(f, app, s);
    }
    let screen = app.screen();
    if screen == Screen::Pane {
        draw_tabs(f, app, a.tabs);
        draw_header(f, app, a.header);
        draw_term(f, app, a.term);
    } else {
        let main = a.page();
        common::fill_bg(f, main);
        match (screen, app.selected_run()) {
            (Screen::Board, _) => board::draw(f, app, main),
            (Screen::Usage, _) => usage::draw(f, app, main),
            (Screen::Settings, _) => settings::draw(f, app, main),
            (Screen::Hub, _) => {
                if let Some(s) = app.selected_hub() {
                    hub::draw(f, app, s, main);
                }
            }
            (Screen::Run, Some(r)) => run::draw(f, app, r, main),
            (Screen::Intake, Some(r)) => intake::draw(f, app, r, main),
            (Screen::Gate, Some(r)) => gate::draw(f, app, r, main),
            _ => {}
        }
    }
    draw_status(f, app, a.status);
    draw_toast(f, app, a.page());
    if let Some(m) = &app.modal {
        draw_modal(f, app, m);
    }
}

// ---- modals ----

fn popup(f: &mut Frame, title: &str, w: u16, h: u16) -> Rect {
    let area = f.area();
    let w = w.min(area.width.saturating_sub(2)).max(10);
    let h = h.min(area.height.saturating_sub(2)).max(3);
    let r = Rect::new(
        area.x + (area.width.saturating_sub(w)) / 2,
        area.y + (area.height.saturating_sub(h)) / 3,
        w,
        h,
    );
    shadow(f, r);
    f.render_widget(Clear, r);
    let block = Block::bordered()
        .border_type(ratatui::widgets::BorderType::Rounded)
        .title(common::title(title))
        .border_style(Style::default().fg(theme::BLUE))
        .style(Style::default().bg(theme::SURFACE).fg(theme::TEXT));
    let inner = block.inner(r);
    f.render_widget(block, r);
    inner
}

/// Draw a one-line text input with a label and put the terminal cursor in it.
fn draw_input(f: &mut Frame, area: Rect, label: &str, input: &TextInput) {
    let line = Line::from(vec![
        Span::styled(label.to_string(), Style::default().fg(theme::BLUE)),
        Span::raw(input.value()),
    ]);
    f.render_widget(line, area);
    let prefix = label.chars().count() as u16;
    let before: String = input.value().chars().take(input.cursor()).collect();
    let x = area.x + prefix + ratatui::text::Line::from(before).width() as u16;
    if x < area.x + area.width {
        f.set_cursor_position(Position::new(x, area.y));
    }
}

fn draw_picker<T: Clone>(f: &mut Frame, area: Rect, p: &Picker<T>) {
    if area.height == 0 {
        return;
    }
    draw_input(f, Rect { height: 1, ..area }, "> ", &p.query);
    let list = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    let h = list.height as usize;
    let offset = if p.cursor >= h { p.cursor + 1 - h } else { 0 };
    for (row, (k, &idx)) in p
        .filtered
        .iter()
        .enumerate()
        .skip(offset)
        .take(h)
        .enumerate()
    {
        let label = truncate(&p.items[idx].0, list.width as usize - 2);
        let r = Rect::new(list.x, list.y + row as u16, list.width, 1);
        let line = if k == p.cursor {
            Line::from(format!("▶ {label}")).style(theme::bold(theme::TEXT).bg(theme::SELECTED_BG))
        } else {
            Line::from(format!("  {label}"))
        };
        if k == p.cursor {
            f.buffer_mut()
                .set_style(r, Style::default().bg(theme::SELECTED_BG));
        }
        f.render_widget(line, r);
    }
    if p.filtered.is_empty() {
        f.render_widget(
            Line::from("  no matches").fg(theme::DIM),
            Rect { height: 1, ..list },
        );
    }
}

/// A multi-line editor; puts the cursor in it when `focused`. Scrolls to keep it visible.
fn draw_textarea(f: &mut Frame, area: Rect, t: &TextArea, focused: bool) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let (lines, (cy, cx)) = t.wrapped(area.width as usize);
    let h = area.height as usize;
    let offset = if cy >= h { cy + 1 - h } else { 0 };
    let style = if focused {
        Style::default()
    } else {
        Style::default().fg(theme::MUTED)
    };
    for (k, l) in lines.iter().skip(offset).take(h).enumerate() {
        f.render_widget(
            Line::from(l.clone()).style(style),
            Rect {
                y: area.y + k as u16,
                height: 1,
                ..area
            },
        );
    }
    if focused {
        f.set_cursor_position(Position::new(
            area.x + cx as u16,
            area.y + (cy - offset) as u16,
        ));
    }
}

fn draw_palette(f: &mut Frame, p: &Palette) {
    let mut title = if p.commands_only() {
        "Palette · commands".to_string()
    } else {
        "Palette".to_string()
    };
    if p.scoped
        && let Some((_, name)) = &p.scope_project
    {
        title = format!("Palette · {name}");
    }
    let inner = popup(f, &title, 96, 24);
    if inner.height < 3 {
        return;
    }
    draw_input(f, Rect { height: 1, ..inner }, "> ", &p.query);
    let hint = Rect {
        y: inner.bottom() - 1,
        height: 1,
        ..inner
    };
    let scope = if p.scope_project.is_some() {
        "Tab scope to project · "
    } else {
        ""
    };
    f.render_widget(
        Line::from(format!(
            "{scope}> commands only · ↑↓ move · Enter run · Esc close"
        ))
        .fg(theme::DIM),
        hint,
    );
    let list = Rect {
        y: inner.y + 1,
        height: inner.height.saturating_sub(2),
        ..inner
    };
    // Rows with section headers.
    let mut rows: Vec<(Option<usize>, Line)> = vec![];
    let mut last = None;
    for (i, (section, label, _)) in p.entries.iter().enumerate() {
        if last != Some(*section) {
            let mut t = section.title().to_string();
            if *section == crate::palette::Section::RunActions
                && let Some(rt) = &p.run_title
            {
                t = format!("{t}: {rt}");
            }
            rows.push((None, Line::from(Span::styled(t, theme::bold(theme::BLUE)))));
            last = Some(*section);
        }
        rows.push((
            Some(i),
            Line::from(format!("  {}", truncate(label, list.width as usize - 2))),
        ));
    }
    if p.entries.is_empty() {
        rows.push((None, Line::from("  no matches").fg(theme::DIM)));
    }
    let cur_row = rows
        .iter()
        .position(|(i, _)| *i == Some(p.cursor))
        .unwrap_or(0);
    let h = list.height as usize;
    let offset = if cur_row >= h { cur_row + 1 - h } else { 0 };
    for (k, (i, line)) in rows.into_iter().enumerate().skip(offset).take(h) {
        let r = Rect {
            y: list.y + (k - offset) as u16,
            height: 1,
            ..list
        };
        if i == Some(p.cursor) {
            f.buffer_mut().set_style(r, theme::selected());
            f.render_widget(line.style(Style::default().bold()), r);
        } else {
            f.render_widget(line, r);
        }
    }
}

/// The New dialog: the project page, or the one-page form.
fn draw_new(f: &mut Frame, app: &App, m: &NewModal) {
    let h = f.area().height.saturating_sub(6).min(26);
    if m.page == NewPage::Project {
        let inner = popup(f, "New: project", 70, h.min(18));
        let [list, foot] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
        draw_picker(f, list, &m.projects);
        f.render_widget(
            Line::from("Type to filter · ↑↓ move · Enter choose · Esc cancel").fg(theme::DIM),
            foot,
        );
        return;
    }
    let name = m
        .project_id
        .as_deref()
        .and_then(|id| app.state.project(id))
        .map(|p| p.name.clone())
        .unwrap_or_default();
    // Branch list rows when it's expanded (the typed name + matching branches).
    let branch_rows = (1 + 1 + m.branch.filtered.len() as u16).min(8);
    let height = match m.kind {
        NewKind::Normal | NewKind::Hub => {
            let mut rows = 4; // project, kind, title, worktree
            if m.effective_worktree() {
                rows += if m.focus == NewField::Branch {
                    branch_rows
                } else {
                    1
                };
            }
            rows + 1 + 2 + 2 // agent, gap + footer, borders
        }
        NewKind::Builder if !m.is_git => 4 + 2 + 2,
        NewKind::Builder => 22,
    };
    let inner = popup(f, &format!("New: {name}"), 90, height.min(h));
    if inner.height < 4 {
        return;
    }
    let foot = Rect {
        y: inner.bottom() - 1,
        height: 1,
        ..inner
    };
    let body = Rect {
        height: inner.height - 2,
        ..inner
    };
    const LABEL: u16 = 12;
    let focus = m.focus;
    // A label cell; the focused row gets a marker and highlight.
    let label = |field: Option<NewField>, text: &str| -> Span<'static> {
        let s = format!("{:<w$}", text, w = LABEL as usize - 2);
        if field.is_some_and(|x| x == focus) {
            Span::styled(format!("▶ {s}"), theme::bold(theme::BLUE))
        } else {
            Span::styled(format!("  {s}"), Style::default().fg(theme::DIM))
        }
    };
    // Choice spans: the chosen option highlighted, the others dim.
    let choices = |opts: Vec<(String, bool)>, focused: bool| -> Vec<Span<'static>> {
        let mut v = vec![];
        for (k, (o, on)) in opts.into_iter().enumerate() {
            if k > 0 {
                v.push(Span::raw("  "));
            }
            v.push(if on {
                let st = if focused {
                    theme::bold(theme::TEXT).bg(theme::SELECTED_BG)
                } else {
                    theme::bold(theme::TEXT)
                };
                Span::styled(format!(" {o} "), st)
            } else {
                Span::styled(format!(" {o} "), Style::default().fg(theme::DIM))
            });
        }
        v
    };
    let mut y = body.y;
    let line = |f: &mut Frame, y: &mut u16, l: Line| {
        if *y < body.bottom() {
            f.render_widget(
                l,
                Rect {
                    y: *y,
                    height: 1,
                    ..body
                },
            );
            *y += 1;
        }
    };
    let value_area = |y: u16| Rect {
        x: body.x + LABEL + 1,
        y,
        width: body.width.saturating_sub(LABEL + 1),
        height: 1,
    };
    let mut proj = vec![
        label(Some(NewField::Project), "Project"),
        Span::raw(format!(" {name}")),
    ];
    if focus == NewField::Project {
        proj.push("  (Enter or ←/→ to change)".fg(theme::DIM));
    }
    line(f, &mut y, Line::from(proj));
    let mut kind = vec![label(Some(NewField::Kind), "Kind")];
    kind.extend(choices(
        vec![
            ("Normal session".into(), m.kind == NewKind::Normal),
            ("Hub".into(), m.kind == NewKind::Hub),
            ("Builder request".into(), m.kind == NewKind::Builder),
        ],
        focus == NewField::Kind,
    ));
    line(f, &mut y, Line::from(kind));
    match m.kind {
        NewKind::Normal | NewKind::Hub => {
            if focus == NewField::Title && y < body.bottom() {
                f.render_widget(
                    Line::from(label(Some(NewField::Title), "Title")),
                    Rect {
                        y,
                        height: 1,
                        ..body
                    },
                );
                draw_input(f, value_area(y), "", &m.title);
                y += 1;
            } else {
                let v = m.title.value();
                let v = if v.is_empty() {
                    " required".fg(theme::DIM)
                } else {
                    Span::raw(format!(" {v}"))
                };
                line(
                    f,
                    &mut y,
                    Line::from(vec![label(Some(NewField::Title), "Title"), v]),
                );
            }
            if m.is_git {
                let mut wt = vec![label(Some(NewField::Worktree), "Worktree")];
                wt.extend(choices(
                    vec![("yes".into(), m.worktree), ("no".into(), !m.worktree)],
                    focus == NewField::Worktree,
                ));
                line(f, &mut y, Line::from(wt));
            } else {
                line(
                    f,
                    &mut y,
                    Line::from(vec![
                        label(None, "Worktree"),
                        "no (not a git repo)".fg(theme::DIM),
                    ]),
                );
            }
            if m.effective_worktree() {
                // Leave room for the agent row.
                let room = body.bottom().saturating_sub(y + 1);
                if focus == NewField::Branch && room > 0 {
                    let hgt = room.min(branch_rows);
                    f.render_widget(
                        Line::from(label(Some(NewField::Branch), "Branch")),
                        Rect {
                            y,
                            height: 1,
                            ..body
                        },
                    );
                    draw_branch_chooser(
                        f,
                        Rect {
                            x: body.x + LABEL + 1,
                            y,
                            width: body.width.saturating_sub(LABEL + 1),
                            height: hgt,
                        },
                        &m.branch,
                    );
                    y += hgt;
                } else {
                    let b = m.branch.selected();
                    let kind = match (m.branch.selected_exists(), b.remote) {
                        _ if b.name.is_empty() => "follows the title".to_string(),
                        _ if b
                            .checked_out
                            .as_deref()
                            .is_some_and(|p| app.is_project_dir(m.project_id.as_deref(), p)) =>
                        {
                            "checked out in the project folder: no worktree, runs there".to_string()
                        }
                        _ if b.checked_out.is_some() => format!(
                            "checked out in {}: pick another",
                            b.checked_out
                                .as_deref()
                                .unwrap_or(std::path::Path::new(""))
                                .display()
                        ),
                        (false, _) => "new".to_string(),
                        (true, false) => "existing".to_string(),
                        (true, true) => "tracking remote".to_string(),
                    };
                    line(
                        f,
                        &mut y,
                        Line::from(vec![
                            label(Some(NewField::Branch), "Branch"),
                            Span::raw(format!(" {}", b.name)),
                            format!(" ({kind})").fg(theme::DIM),
                        ]),
                    );
                }
            }
            let mut ag = vec![label(Some(NewField::Agent), "Agent")];
            ag.extend(choices(
                m.agents
                    .iter()
                    .enumerate()
                    .map(|(k, a)| (a.clone(), k == m.agent))
                    .collect(),
                focus == NewField::Agent,
            ));
            line(f, &mut y, Line::from(ag));
        }
        NewKind::Builder if !m.is_git => {
            line(f, &mut y, Line::from(""));
            line(
                f,
                &mut y,
                Line::from(format!(
                    "  A builder request needs a git repository; {} isn't one.",
                    m.folder
                ))
                .fg(theme::AMBER),
            );
        }
        NewKind::Builder => {
            let mut ws = vec![label(
                m.checked_out.is_some().then_some(NewField::Workspace),
                "Workspace",
            )];
            let mut opts = vec![("new worktree".to_string(), !m.in_place())];
            if let Some(b) = &m.checked_out {
                opts.push((
                    format!("work directly in {} on {b}", m.folder),
                    m.in_place(),
                ));
            }
            ws.extend(choices(opts, focus == NewField::Workspace));
            line(f, &mut y, Line::from(ws));
            let mut tg = vec![label((!m.in_place()).then_some(NewField::Target), "Target")];
            if m.in_place() {
                tg.push(
                    format!(
                        " commit on {} in {} (no merge, no PR)",
                        m.checked_out.as_deref().unwrap_or_default(),
                        m.folder
                    )
                    .fg(theme::DIM),
                );
            } else {
                tg.extend(choices(
                    vec![
                        ("PR".into(), m.target == crate::factory::Target::Pr),
                        (
                            format!("merge into {} locally", m.base),
                            m.target == crate::factory::Target::LocalMerge,
                        ),
                    ],
                    focus == NewField::Target,
                ));
            }
            line(f, &mut y, Line::from(tg));
            let mut rv = vec![label(Some(NewField::Review), "Review")];
            rv.extend(choices(
                vec![
                    ("review".into(), !m.skip_review),
                    ("skip".into(), m.skip_review),
                ],
                focus == NewField::Review,
            ));
            line(f, &mut y, Line::from(rv));
            if !m.skip_review {
                use crate::factory::RunReviewer;
                let mut rr = vec![label(Some(NewField::Reviewer), "Reviewer")];
                rr.extend(choices(
                    vec![
                        ("built-in".into(), m.reviewer == RunReviewer::Builtin),
                        ("syna".into(), m.reviewer == RunReviewer::Syna),
                    ],
                    focus == NewField::Reviewer,
                ));
                line(f, &mut y, Line::from(rr));
                let mut fu = vec![label(Some(NewField::FollowUps), "Follow-ups")];
                fu.extend(choices(
                    vec![
                        ("auto".into(), !m.approve_findings),
                        ("approve".into(), m.approve_findings),
                    ],
                    focus == NewField::FollowUps,
                ));
                line(f, &mut y, Line::from(fu));
            }
            line(
                f,
                &mut y,
                Line::from(vec![
                    label(Some(NewField::Request), "Request"),
                    " Describe the change, or paste a Linear issue key / URL.".fg(theme::DIM),
                ]),
            );
            if y < body.bottom() {
                let area = Rect {
                    x: body.x + 2,
                    y,
                    width: body.width.saturating_sub(2),
                    height: body.bottom() - y,
                };
                draw_textarea(f, area, &m.request, focus == NewField::Request);
            }
        }
    }
    let keys = match focus {
        NewField::Branch => {
            "type to filter · ↑↓ pick existing · Tab next · ctrl-s create · Esc cancel"
        }
        NewField::Request => {
            "Enter newline · Tab/shift-Tab move · ctrl-s / alt-enter submit · Esc cancel"
        }
        NewField::Title => "Tab/↑↓ move · Enter next · ctrl-s create · Esc cancel",
        _ => "Tab/↑↓ move · ←→/space change · Enter next · ctrl-s submit · Esc cancel",
    };
    f.render_widget(Line::from(keys).fg(theme::DIM), foot);
}

fn draw_branch_chooser(f: &mut Frame, area: Rect, c: &BranchChooser) {
    if area.height == 0 {
        return;
    }
    draw_input(f, Rect { height: 1, ..area }, "", &c.input);
    if c.input.value().is_empty() {
        f.render_widget(
            Line::from(c.default.as_str()).fg(theme::DIM),
            Rect { height: 1, ..area },
        );
    }
    let list = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    let typed = c.typed();
    let found = c.branches.iter().find(|b| b.name == typed);
    let first = match found {
        Some(b) if b.remote => format!("track {typed}"),
        Some(_) => format!("use {typed}"),
        None => format!("new branch {typed}"),
    };
    let tag = |b: &Branch| -> Option<Span<'static>> {
        if b.remote {
            Some(" remote".fg(theme::DIM))
        } else {
            b.checked_out
                .as_ref()
                .map(|p| format!(" checked out in {}", p.display()).fg(theme::DIM))
        }
    };
    let mut first_spans = vec!["+ ".green(), Span::raw(first)];
    first_spans.extend(found.and_then(tag));
    let mut rows: Vec<Line> = vec![Line::from(first_spans)];
    for &i in &c.filtered {
        let b = &c.branches[i];
        let mut spans = vec![Span::raw("  "), Span::raw(b.name.clone())];
        spans.extend(tag(b));
        rows.push(Line::from(spans));
    }
    // Keep the cursor row visible.
    let h = list.height as usize;
    let skip = c.cursor.saturating_sub(h.saturating_sub(1));
    for (k, line) in rows.into_iter().enumerate().skip(skip).take(h) {
        let r = Rect {
            y: list.y + (k - skip) as u16,
            height: 1,
            ..list
        };
        if k == c.cursor {
            f.buffer_mut()
                .set_style(r, Style::default().bg(theme::SELECTED_BG));
        }
        f.render_widget(line, r);
    }
}

/// Does a help row match every (lowercased) query term?
fn help_match(terms: &[String], hay: &str) -> bool {
    let hay = hay.to_lowercase();
    terms.iter().all(|t| hay.contains(t.as_str()))
}

/// Split `text` into spans, with the parts that match a query term bold and underlined.
fn highlight(text: &str, terms: &[String], base: Style) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = text.chars().flat_map(|c| c.to_lowercase().next()).collect();
    if terms.is_empty() {
        return vec![Span::styled(text.to_string(), base)];
    }
    let mut hit = vec![false; chars.len()];
    for t in terms {
        let t: Vec<char> = t.chars().collect();
        if t.is_empty() || t.len() > lower.len() {
            continue;
        }
        for i in 0..=lower.len() - t.len() {
            if lower[i..i + t.len()] == t[..] {
                hit[i..i + t.len()].iter_mut().for_each(|h| *h = true);
            }
        }
    }
    let mut spans = vec![];
    let mut i = 0;
    while i < chars.len() {
        let on = hit[i];
        let j = (i..chars.len())
            .find(|&j| hit[j] != on)
            .unwrap_or(chars.len());
        let style = if on {
            base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            base
        };
        spans.push(Span::styled(chars[i..j].iter().collect::<String>(), style));
        i = j;
    }
    spans
}

/// The help modal's lines, filtered by `query`: a row is kept when every whitespace-separated
/// term is in its section title, keys or description. An empty query shows everything.
fn help_lines(app: &App, query: &str) -> Vec<Line<'static>> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let filtering = !terms.is_empty();
    let mut lines = vec![];
    let leader = format!(
        "{}  always returns to NORMAL; twice sends it to the pane",
        app.leader
    );
    if !filtering || help_match(&terms, &format!("Leader {leader}")) {
        let mut l = vec!["Leader ".cyan().bold()];
        l.extend(highlight(&leader, &terms, Style::default()));
        lines.push(Line::from(l));
    }
    let insert = "INSERT mode sends every key to the pane. On an attached run pane, leader or esc returns to the run.";
    if !filtering || help_match(&terms, insert) {
        lines.push(Line::from(highlight(
            insert,
            &terms,
            Style::default().fg(theme::DIM),
        )));
    }
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    // The current screen's section first.
    let current = app.screen().ctx();
    let mut order = vec![Ctx::Global];
    order.extend(
        current
            .chain()
            .iter()
            .copied()
            .filter(|c| *c != Ctx::Global),
    );
    let rest: Vec<Ctx> = Ctx::ALL
        .iter()
        .copied()
        .filter(|c| !order.contains(c))
        .collect();
    order.extend(rest);
    for ctx in order {
        let here = ctx == current && ctx != Ctx::Global;
        let title = ctx.title();
        let mut rows = vec![];
        let mut seen = vec![];
        for a in Action::all().into_iter().filter(|a| a.context() == ctx) {
            let (keys, desc) = match a.family() {
                Some((_, keys, desc)) => {
                    if seen.contains(&keys) {
                        continue;
                    }
                    seen.push(keys);
                    (keys.to_string(), desc.to_string())
                }
                None => (app.keymap.keys_for(a).join(", "), a.description()),
            };
            if keys.is_empty()
                || (filtering && !help_match(&terms, &format!("{title} {keys} {desc}")))
            {
                continue;
            }
            let mut row = vec![Span::styled(
                format!("{keys:>22}  "),
                Style::default().fg(theme::AMBER),
            )];
            row.extend(highlight(&desc, &terms, Style::default()));
            rows.push(Line::from(row));
        }
        if filtering && rows.is_empty() {
            continue;
        }
        let mut head = vec![Span::styled(
            title.to_string(),
            Style::default().fg(theme::BLUE).bold(),
        )];
        if here {
            head.push(Span::styled("  (this screen)", theme::muted()));
        }
        lines.push(Line::from(head));
        lines.extend(rows);
        lines.push(Line::from(""));
    }
    for note in [
        "Text editors (new request, PR body, notes): Enter = newline; alt-enter, ctrl-enter or ctrl-s = submit; esc = cancel.",
        "Terminals without the kitty keyboard protocol can't tell alt-shift-enter or shift-backspace apart:",
        "  use ctrl-s (submit / approve), ctrl-a (let it assume) and alt-backspace (reject / discard) instead.",
        "Palette: Tab scopes runs to the current project; a leading > shows commands only.",
    ] {
        if !filtering || help_match(&terms, note) {
            lines.push(Line::from(highlight(
                note,
                &terms,
                Style::default().fg(theme::DIM),
            )));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(format!("No keys match \"{}\"", query.trim())).fg(theme::DIM));
    }
    lines
}

fn is_local_merge(app: &App, run_id: &str) -> bool {
    app.state
        .run(run_id)
        .is_some_and(|r| r.target == crate::factory::Target::LocalMerge)
}

fn draw_modal(f: &mut Frame, app: &App, m: &Modal) {
    match m {
        Modal::New(m) => draw_new(f, app, m),
        Modal::NewPane { picker, .. } => {
            let inner = popup(f, &picker.title, 50, 10);
            draw_picker(f, inner, picker);
        }
        Modal::Switcher(p) => {
            let inner = popup(f, &p.title, 80, 20);
            draw_picker(f, inner, p);
        }
        Modal::Palette(p) => draw_palette(f, p),
        Modal::Text {
            title,
            lines,
            scroll,
        } => {
            let h = f.area().height.saturating_sub(4);
            let w = f.area().width.saturating_sub(6).min(140);
            let inner = popup(f, &format!("{title}  (j/k scroll, q closes)"), w, h);
            let body: Vec<Line> = lines
                .iter()
                .skip(*scroll)
                .take(inner.height as usize)
                .map(|l| {
                    let color = if l.starts_with("+++") || l.starts_with("---") {
                        theme::TEXT
                    } else if l.starts_with('+') {
                        theme::GREEN
                    } else if l.starts_with('-') {
                        theme::CORAL
                    } else if l.starts_with("@@") {
                        theme::BLUE
                    } else if l.starts_with("diff ") {
                        theme::AMBER
                    } else {
                        theme::MUTED
                    };
                    Line::from(Span::styled(l.clone(), Style::default().fg(color)))
                })
                .collect();
            f.render_widget(Paragraph::new(body), inner);
        }
        Modal::AgentView(v) => hub::draw_agent_view(f, app, v),
        Modal::Message { target, input, .. } => {
            let inner = popup(f, &format!("Message {target}"), 80, 12);
            let [body, foot] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
            draw_textarea(f, body, input, true);
            f.render_widget(
                Line::from("alt-enter / ctrl-s send · Esc cancel").fg(theme::DIM),
                foot,
            );
        }
        Modal::Answer {
            agent,
            question,
            options,
            input,
            ..
        } => {
            let width = f.area().width.saturating_sub(2).min(80);
            let mut lines: Vec<String> = run::wrap_text(question, width.saturating_sub(2) as usize);
            for (i, o) in options.iter().enumerate() {
                lines.push(format!("{}) {o}", (b'a' + (i % 26) as u8) as char));
            }
            lines.truncate(8);
            let h = lines.len() as u16 + 4;
            let inner = popup(f, &format!("Answer {agent}"), 80, h);
            let n = lines.len() as u16;
            for (i, l) in lines.into_iter().enumerate() {
                if i as u16 >= inner.height.saturating_sub(2) {
                    break;
                }
                f.render_widget(
                    Line::from(l).fg(theme::MUTED),
                    Rect {
                        y: inner.y + i as u16,
                        height: 1,
                        ..inner
                    },
                );
            }
            let iy = inner.y + n.min(inner.height.saturating_sub(2));
            draw_input(
                f,
                Rect {
                    y: iy,
                    height: 1,
                    ..inner
                },
                "> ",
                input,
            );
            f.render_widget(
                Line::from("Enter send (a letter picks an option) · Esc cancel").fg(theme::DIM),
                Rect {
                    y: iy + 1,
                    height: 1,
                    ..inner
                },
            );
        }
        Modal::Note {
            run_id,
            kind,
            input,
        } => {
            let title = match kind {
                NoteKind::SendBack => "Send back to the workers: note",
                NoteKind::PrNote if is_local_merge(app, run_id) => {
                    "Note for the merge commit message"
                }
                NoteKind::PrNote => "Note for the PR body",
            };
            let inner = popup(f, title, 80, 12);
            let [body, foot] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
            draw_textarea(f, body, input, true);
            f.render_widget(
                Line::from("alt-enter / ctrl-s submit · Esc cancel").fg(theme::DIM),
                foot,
            );
        }
        Modal::EditPr {
            run_id,
            title,
            body,
            body_focus,
        } => {
            let h = f.area().height.saturating_sub(6).min(30);
            let heading = if is_local_merge(app, run_id) {
                "Edit merge commit"
            } else {
                "Edit pull request"
            };
            let inner = popup(f, heading, 100, h);
            let [t, sep, b, foot] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .areas(inner);
            if *body_focus {
                let line = Line::from(vec![
                    Span::styled("Title: ", theme::muted()),
                    Span::raw(title.value()),
                ]);
                f.render_widget(line, t);
            } else {
                draw_input(f, t, "Title: ", title);
            }
            f.render_widget(
                Line::from("─".repeat(sep.width as usize)).fg(theme::DIM),
                sep,
            );
            draw_textarea(f, b, body, *body_focus);
            f.render_widget(
                Line::from("Tab switch field · alt-enter / ctrl-s save · Esc discard")
                    .fg(theme::DIM),
                foot,
            );
        }
        Modal::Escalation { run_id } => {
            let name = app
                .state
                .run(run_id)
                .map(|r| format!("{} {}", r.short_id(), r.title))
                .unwrap_or_default();
            let syna_failed = app
                .state
                .run(run_id)
                .is_some_and(|r| r.syna.error.is_some());
            let extra = app
                .state
                .run(run_id)
                .is_some_and(|r| r.offers_extra_round());
            let row = |k: &str, d: &str| {
                Line::from(vec![
                    Span::styled(format!(" {k} "), theme::kbd()),
                    Span::raw(format!("  {d}")),
                ])
            };
            let mut lines = if syna_failed {
                vec![
                    row("t", "retry the syna review"),
                    row("b", "review this round with the built-in reviewer"),
                ]
            } else if extra {
                vec![row("r", "one more build/review round")]
            } else {
                Vec::new()
            };
            lines.push(row(
                "g",
                "go to the gate anyway (findings listed in the PR)",
            ));
            lines.push(row("X", "abort the run"));
            lines.push(Line::from(" Esc cancel").fg(theme::DIM));
            let inner = popup(f, &format!("Escalated: {name}"), 64, lines.len() as u16 + 2);
            f.render_widget(Paragraph::new(lines), inner);
        }
        Modal::ApproveFindings {
            run_id,
            items,
            cursor,
            detail,
        } => {
            let run = app.state.run(run_id);
            let round = run.map(|r| r.shown_round()).unwrap_or(0);
            if let Some(scroll) = detail {
                let fd = items
                    .get(*cursor)
                    .and_then(|(id, _)| run.and_then(|r| r.findings.iter().find(|f| f.id == *id)));
                let act = items.get(*cursor).is_some_and(|i| i.1);
                let h = f.area().height.saturating_sub(4);
                let w = f.area().width.saturating_sub(6).min(120);
                let inner = popup(
                    f,
                    &format!("Finding {}/{} (round {round})", cursor + 1, items.len()),
                    w,
                    h,
                );
                let [body, foot] =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
                let mut lines: Vec<Line> = Vec::new();
                if let Some(fd) = fd {
                    let mut head = format!(
                        "{} {} {}",
                        if act { "[x]" } else { "[ ]" },
                        fd.level(),
                        if fd.severity == crate::factory::Severity::Blocking {
                            "blocking"
                        } else {
                            "nit"
                        }
                    );
                    if fd.muted {
                        head.push_str(" (muted)");
                    }
                    if let (Some(r), Some(wid)) = (run, &fd.worker) {
                        head.push_str(&format!(" · {}", r.agent_name(wid)));
                    }
                    if let Some(file) = &fd.file {
                        match fd.line {
                            Some(l) => head.push_str(&format!(" · {file}:{l}")),
                            None => head.push_str(&format!(" · {file}")),
                        }
                    }
                    let style = if act {
                        Style::default().fg(theme::severity_color(fd.severity))
                    } else {
                        theme::dim()
                    };
                    lines.push(Line::from(Span::styled(head, style)));
                    lines.push(Line::from(""));
                    for l in run::wrap_text(&fd.text, body.width as usize) {
                        lines.push(Line::from(l));
                    }
                }
                let scroll =
                    (*scroll as usize).min(lines.len().saturating_sub(body.height as usize));
                f.render_widget(Paragraph::new(lines[scroll..].to_vec()), body);
                f.render_widget(
                    Line::from("j/k scroll · n/p next/prev · space toggle · enter send · esc back")
                        .fg(theme::DIM),
                    foot,
                );
                return;
            }
            let h = (items.len() as u16 + 3).clamp(5, 20);
            let inner = popup(f, &format!("Review findings (round {round})"), 90, h);
            let [list, foot] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
            let w = list.width as usize;
            let top = cursor.saturating_sub((list.height as usize).saturating_sub(1));
            let lines: Vec<Line> = items
                .iter()
                .enumerate()
                .skip(top)
                .map(|(i, (id, act))| {
                    let fd = run.and_then(|r| r.findings.iter().find(|f| f.id == *id));
                    let mut text = format!("{} ", if *act { "[x]" } else { "[ ]" });
                    if let Some(fd) = fd {
                        text.push_str(&format!("{:<8} ", fd.level()));
                        if let (Some(r), Some(wid)) = (run, &fd.worker) {
                            text.push_str(&format!("{} ", r.agent_name(wid)));
                        }
                        if let Some(file) = &fd.file {
                            match fd.line {
                                Some(l) => text.push_str(&format!("{file}:{l} ")),
                                None => text.push_str(&format!("{file} ")),
                            }
                        }
                        text.push_str(fd.text.lines().next().unwrap_or(""));
                    }
                    let st = if i == *cursor {
                        Style::default().fg(theme::BG).bg(theme::AMBER)
                    } else if *act {
                        Style::default()
                    } else {
                        theme::dim()
                    };
                    Line::from(Span::styled(truncate(&text, w), st))
                })
                .collect();
            f.render_widget(Paragraph::new(lines), list);
            f.render_widget(
                Line::from("space toggle · v view · a all · s none · enter send · esc later")
                    .fg(theme::DIM),
                foot,
            );
        }
        Modal::Respond { picker, .. } => {
            let inner = popup(f, &picker.title, 72, 9);
            let [list, foot] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
            draw_picker(f, list, picker);
            f.render_widget(Line::from("Enter choose · Esc cancel").dark_gray(), foot);
        }
        Modal::RunOptions { picker, .. } => {
            let inner = popup(f, &picker.title, 64, 9);
            let [list, foot] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
            draw_picker(f, list, picker);
            f.render_widget(Line::from("Enter choose · Esc cancel").dark_gray(), foot);
        }
        Modal::Plan { run_id, scroll } => {
            let Some(r) = app.state.run(run_id) else {
                return;
            };
            let h = f.area().height.saturating_sub(4);
            let w = f.area().width.saturating_sub(6).min(120);
            let inner = popup(
                f,
                &format!(
                    "Plan · {} {}  (j/k scroll, q closes)",
                    r.short_id(),
                    r.title
                ),
                w,
                h,
            );
            let lines = run::plan_lines(r, inner.width as usize);
            let scroll = (*scroll).min(lines.len().saturating_sub(inner.height as usize));
            f.render_widget(Paragraph::new(lines[scroll..].to_vec()), inner);
        }
        Modal::FollowUp { run_id } => {
            let Some(r) = app.state.run(run_id) else {
                return;
            };
            let tasks = r
                .pending_plan
                .as_ref()
                .map(|p| p.tasks.as_slice())
                .unwrap_or(&[]);
            let w: u16 = 84;
            let tw = w.saturating_sub(8) as usize;
            let mut lines = vec![
                Line::from(Span::styled(
                    format!(
                        " The orchestrator proposed {} more task(s) for this run.",
                        tasks.len()
                    ),
                    theme::text(),
                )),
                Line::from(Span::styled(
                    " Confirming starts new workers in the same worktree; earlier work is kept.",
                    theme::muted(),
                )),
                Line::from(""),
            ];
            for t in tasks {
                let who = t
                    .worker
                    .map(|k| format!("w{k}"))
                    .unwrap_or_else(|| "w?".into());
                let mut head = vec![
                    Span::styled(format!(" {who:<4}"), Style::default().fg(theme::BLUE)),
                    Span::styled(common::truncate(&t.title, tw), theme::bold(theme::TEXT)),
                ];
                if let Some(m) = t.model.as_deref().filter(|m| !m.trim().is_empty()) {
                    head.push(Span::styled(format!("  {m}"), theme::muted()));
                }
                lines.push(Line::from(head));
                if !t.files.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("      {}", common::truncate(&t.files.join(", "), tw)),
                        theme::muted(),
                    )));
                }
                if let Some(d) = t.detail.lines().map(str::trim).find(|l| !l.is_empty()) {
                    lines.push(Line::from(Span::styled(
                        format!("      {}", common::truncate(d, tw)),
                        theme::dim(),
                    )));
                }
            }
            let h = lines.len() as u16 + 4 + 2;
            let inner = popup(
                f,
                &format!("Follow-up plan: {} {}", r.short_id(), r.title),
                w,
                h,
            );
            let [list, keys] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(4)]).areas(inner);
            f.render_widget(Paragraph::new(lines), list);
            let row = |k: &str, d: &str| {
                Line::from(vec![
                    Span::styled(format!(" {k} "), theme::kbd()),
                    Span::raw(format!("  {d}")),
                ])
            };
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(""),
                    row("a", "confirm: start a follow-up round with these tasks"),
                    row("r", "decline: the orchestrator is told"),
                    Line::from(" Esc decide later").fg(theme::DIM),
                ]),
                keys,
            );
        }
        Modal::Confirm(c) => {
            let w = (c.prompt.chars().count() as u16 + 4).max(30);
            let inner = popup(f, "Confirm", w, 3);
            f.render_widget(
                Paragraph::new(c.prompt.clone()).wrap(Wrap { trim: true }),
                inner,
            );
        }
        Modal::Help { scroll, query } => {
            let lines = help_lines(app, &query.value());
            let h = (lines.len() as u16 + 3).min(f.area().height.saturating_sub(2));
            let inner = popup(f, "Keys (type to filter, ↑/↓ scroll, esc closes)", 110, h);
            if inner.height == 0 {
                return;
            }
            draw_input(f, Rect { height: 1, ..inner }, "/ ", query);
            let body = Rect {
                y: inner.y + 1,
                height: inner.height - 1,
                ..inner
            };
            // Don't scroll past the last line.
            let max = lines.len().saturating_sub(body.height as usize) as u16;
            f.render_widget(Paragraph::new(lines).scroll(((*scroll).min(max), 0)), body);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::app_with_state;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn render(app: &App, w: u16, h: u16) -> (String, ratatui::buffer::Buffer) {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        let buf = t.backend().buffer().clone();
        let mut s = String::new();
        for y in 0..h {
            for x in 0..w {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        (s, buf)
    }

    #[test]
    fn branch_step_lists_real_branches() {
        let root = std::env::temp_dir().join(format!("mimir-ui-branches-{}", std::process::id()));
        let repo = root.join("shop");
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
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&["branch", "feature/existing-one"]);

        let cfg = crate::config::Config {
            projects_dirs: vec![root.display().to_string()],
            ..Default::default()
        };
        let mut app = App::new(&cfg, vec!["claude".into()]);
        app.set_term_size(120, 40);
        let mut st = crate::sidebar::tests::fake_state();
        st.projects[0].path = repo.clone();
        st.ui.selected_session = Some("s1".into());
        app.handle_server(crate::protocol::ServerMsg::State(st));
        let k = |c| KeyEvent::new(c, KeyModifiers::NONE);
        app.handle_key(k(KeyCode::Char('N')));
        app.handle_key(k(KeyCode::Enter)); // project
        app.handle_key(k(KeyCode::Char('t'))); // title
        app.handle_key(k(KeyCode::Tab)); // worktree: yes
        app.handle_key(k(KeyCode::Tab)); // branch: the list expands
        let (s, _) = render(&app, 120, 40);
        dump("new session branch", &s);
        assert!(s.contains("new branch mimir/t"), "{s}");
        assert!(s.contains("feature/existing-one"), "{s}");
        app.handle_key(k(KeyCode::Down));
        app.handle_key(k(KeyCode::Enter));
        let (s, _) = render(&app, 120, 40);
        assert!(s.contains("feature/existing-one (existing)"), "{s}");
        app.handle_key(k(KeyCode::Esc));

        // `main` is checked out in the project folder itself: still listed, and picking it
        // starts the session there without a worktree.
        app.handle_key(k(KeyCode::Char('N')));
        app.handle_key(k(KeyCode::Enter));
        app.handle_key(k(KeyCode::Char('t')));
        app.handle_key(k(KeyCode::Tab));
        app.handle_key(k(KeyCode::Tab));
        for ch in "main".chars() {
            app.handle_key(k(KeyCode::Char(ch)));
        }
        let (s, _) = render(&app, 120, 40);
        assert!(s.contains("use main checked out in"), "{s}");
        app.handle_key(k(KeyCode::Enter));
        let (s, _) = render(&app, 120, 40);
        dump("new session branch in project folder", &s);
        assert!(
            s.contains("main (checked out in the project folder: no worktree, runs there)"),
            "{s}"
        );
    }

    fn find(s: &str, needle: &str) -> Option<(u16, u16)> {
        s.lines().enumerate().find_map(|(y, l)| {
            l.find(needle)
                .map(|bx| (l[..bx].chars().count() as u16, y as u16))
        })
    }

    #[test]
    fn layout_sizes() {
        let a = layout(Rect::new(0, 0, 120, 40), Some(SIDEBAR_WIDTH));
        assert_eq!(a.sidebar.unwrap().width, SIDEBAR_WIDTH + 1);
        assert_eq!(a.term, Rect::new(33, 1 + TAB_ROWS, 87, 38 - TAB_ROWS));
        let a = layout(Rect::new(0, 0, 120, 40), None);
        assert!(a.sidebar.is_none());
        assert_eq!(a.term.width, 120);
    }

    #[test]
    fn layout_custom_sidebar_width() {
        let a = layout(Rect::new(0, 0, 120, 40), Some(50));
        assert_eq!(a.sidebar.unwrap().width, 51);
        assert_eq!(a.term, Rect::new(51, 1 + TAB_ROWS, 69, 38 - TAB_ROWS));
        // Too narrow is raised to the minimum.
        let a = layout(Rect::new(0, 0, 120, 40), Some(5));
        assert_eq!(a.sidebar.unwrap().width, SIDEBAR_MIN_WIDTH + 1);
    }

    #[test]
    fn sidebar_width_clamped_on_narrow_terminals() {
        assert_eq!(clamp_sidebar_width(32, 120), 32);
        assert_eq!(clamp_sidebar_width(200, 120), 99);
        assert_eq!(clamp_sidebar_width(5, 120), SIDEBAR_MIN_WIDTH);
        assert_eq!(clamp_sidebar_width(32, 30), SIDEBAR_MIN_WIDTH);
        // The right side keeps at least 20 columns.
        let a = layout(Rect::new(0, 0, 60, 20), Some(55));
        assert_eq!(a.sidebar.unwrap().width, 40);
        assert_eq!(a.term.width, 20);
        // Too narrow for any sidebar: hidden.
        let a = layout(Rect::new(0, 0, 40, 20), Some(32));
        assert!(a.sidebar.is_none());
        assert_eq!(a.term.width, 40);
    }

    #[test]
    fn context_size_in_sidebar_and_header() {
        let mut app = app_with_state();
        let mut st = app.state.clone();
        st.sessions[0].panes[0].context_tokens = Some(129_160);
        app.handle_server(crate::protocol::ServerMsg::State(st));
        let (s, _) = render(&app, 120, 30);
        let line = s.lines().find(|l| l.contains("fix login")).unwrap();
        assert!(line.contains("129k"), "{s}");
        assert!(s.contains("/ 129k context"), "{s}");
        assert_eq!(fmt_tokens_short(950), "950");
        assert_eq!(fmt_tokens_short(12_400), "12k");
        assert_eq!(fmt_tokens_short(1_234_567), "1.2M");
    }

    #[test]
    fn sidebar_dividers_and_dots() {
        let app = app_with_state();
        let (s, buf) = render(&app, 120, 30);
        assert!(s.contains("── shop (2) ──"), "{s}");
        assert!(s.contains("── api (1) ──"));
        assert!(
            !s.contains("── empty"),
            "projects without sessions are hidden"
        );
        assert!(s.contains("◆ fix login"), "{s}");
        assert!(
            s.contains(&format!("{} refactor ui", theme::spinner(0))),
            "working spinner"
        );
        assert!(s.contains("○ add metrics"));
        assert!(!s.contains("old thing"), "archived hidden");
        // Waiting dot is the attention color.
        let (x, y) = find(&s, "◆").unwrap();
        assert_eq!(buf[(x, y)].fg, theme::RED);
        // Tabs and header for selected session s1.
        assert!(s.contains("1:claude"));
        assert!(s.contains("shop / project dir"));
        assert!(!s.contains("Planning"));
        assert!(s.contains("NORMAL"));
    }

    #[test]
    fn collapsed_and_archived_rendering() {
        let mut app = app_with_state();
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE));
        let (s, _) = render(&app, 120, 30);
        assert!(s.contains("── shop (3) ▸ ──"), "{s}");
        assert!(!s.contains("fix login"));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        let (s, _) = render(&app, 120, 30);
        assert!(s.contains("✕ old thing"), "{s}");
    }

    #[test]
    fn pane_contents_and_worktree_header() {
        let mut app = app_with_state();
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_server(crate::protocol::ServerMsg::Snapshot {
            pane_id: "s2-p1".into(),
            data: b"\x1b[32mhello from claude\x1b[0m".to_vec(),
        });
        let (s, buf) = render(&app, 120, 30);
        dump("pane", &s);
        // The selected tab is a pill flush with the top edge, with half a row below.
        let (tx, ty) = find(&s, "1:claude").unwrap();
        assert_eq!(ty, 1);
        assert_eq!(
            (buf[(tx, 0)].symbol(), buf[(tx, 0)].bg),
            (" ", theme::SELECTED_BG)
        );
        assert_eq!(buf[(tx, 1)].bg, theme::SELECTED_BG);
        assert_eq!(
            (buf[(tx, 2)].symbol(), buf[(tx, 2)].fg),
            ("▀", theme::SELECTED_BG)
        );
        assert!(s.contains("⎇ mimir/refactor-ui (worktree)"), "{s}");
        assert!(s.contains("2:shell"));
        let (x, y) = find(&s, "hello from claude").unwrap();
        assert_eq!((x, y), (SIDEBAR_WIDTH + 1, 1 + TAB_ROWS));
        assert_eq!(buf[(x, y)].fg, Color::Indexed(2));
    }

    #[test]
    fn settings_screen_renders() {
        let mut app = factory_app();
        app.config_path = std::path::PathBuf::from("/tmp/mimir-test/config.toml");
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        app.handle_key(key('g'));
        app.handle_key(key('s'));
        assert_eq!(app.screen(), Screen::Settings);
        let (s, _) = render(&app, 140, 40);
        dump("settings", &s);
        assert!(s.contains(" ⚙ settings "), "{s}");
        assert!(s.contains("/tmp/mimir-test/config.toml"), "{s}");
        assert!(s.contains("General") && s.contains("Factory"), "{s}");
        assert!(s.contains("factory.worker_slots"), "{s}");
        // Defaults are marked, unset optionals say so, the selected row shows its doc.
        assert!(s.contains("default"), "{s}");
        assert!(s.contains("unset"), "{s}");
        assert!(
            s.contains(mimir_core::config_edit::settings()[0].doc),
            "{s}"
        );
        assert!(s.contains("Edited in config.toml"), "{s}");
        assert!(s.contains(" edit"), "{s}");
        // The inline field and its footer.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.settings.editing.is_some());
        let (s, _) = render(&app, 140, 40);
        dump("settings editing", &s);
        assert!(s.contains("enter save"), "{s}");
        // Short terminals scroll to keep the selection visible.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        for _ in 0..30 {
            app.handle_key(key('j'));
        }
        let (s, _) = render(&app, 100, 16);
        dump("settings short", &s);
        let last = mimir_core::config_edit::settings().last().unwrap();
        assert!(s.contains(last.key), "{s}");
    }

    #[test]
    fn usage_screen_renders() {
        use mimir_core::usage::{AgentUsage, ModelTokens, TokenTotals, UsageSample, UsageWindow};
        let mut app = factory_app();
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        // Nothing fetched yet: placeholder in the sidebar and on the screen; no status segment.
        app.handle_key(key('g'));
        app.handle_key(key('u'));
        assert_eq!(app.screen(), Screen::Usage);
        assert!(
            app.outbox
                .iter()
                .any(|m| matches!(m, crate::protocol::ClientMsg::RefreshUsage))
        );
        let (s, _) = render(&app, 140, 30);
        dump("usage empty", &s);
        assert!(s.contains("No usage yet: fetching…"), "{s}");
        assert!(s.contains(" ◔ usage "), "{s}");
        assert!(!s.contains("5h "), "{s}");
        // Only the refresh chip: no board shortcut on this screen.
        assert!(s.contains(" refresh"), "{s}");
        assert!(!s.contains(" board"), "{s}");
        assert!(s.contains("No session token data yet"), "{s}");
        // `r` asks again.
        app.outbox.clear();
        app.handle_key(key('r'));
        assert!(matches!(
            app.outbox.as_slice(),
            [crate::protocol::ClientMsg::RefreshUsage]
        ));

        let now = crate::model::now_secs();
        let win = |key: &str, label: &str, percent: f64, resets_at| UsageWindow {
            key: key.into(),
            label: label.into(),
            percent,
            resets_at,
        };
        let mut st = app.state.clone();
        st.usage = vec![
            AgentUsage {
                agent: "claude".into(),
                plan: Some("team · max 5x".into()),
                windows: vec![
                    win(
                        "session",
                        "Current session",
                        34.4,
                        Some(now + 2 * 3600 + 14 * 60 + 30),
                    ),
                    win(
                        "week",
                        "Current week (all models)",
                        61.0,
                        Some(now + 3 * 86_400 + 4 * 3600 + 30),
                    ),
                    win("week_opus", "Current week (Opus)", 85.0, None),
                ],
                fetched_at: now - 180,
                error: Some("HTTP 429".into()),
                history: [
                    // Session window (5h, resets in ~2h14m, so it started ~2h45m ago):
                    // 4.4% → 34.4% in the last hour runs out before the reset.
                    (
                        "session".to_string(),
                        vec![
                            UsageSample {
                                at: now - 3600,
                                percent: 4.4,
                            },
                            UsageSample {
                                at: now - 1800,
                                percent: 19.0,
                            },
                            UsageSample {
                                at: now,
                                percent: 34.4,
                            },
                        ],
                    ),
                    // Weekly window: slow and steady.
                    (
                        "week".to_string(),
                        vec![
                            UsageSample {
                                at: now - 2 * 86_400,
                                percent: 55.0,
                            },
                            UsageSample {
                                at: now,
                                percent: 61.0,
                            },
                        ],
                    ),
                ]
                .into_iter()
                .collect(),
            },
            AgentUsage {
                agent: "agy".into(),
                plan: None,
                windows: vec![],
                fetched_at: 0,
                error: None,
                history: Default::default(),
            },
        ];
        let tok = |input, output, cache_read, cache_write, turns, model: &str| TokenTotals {
            input,
            output,
            cache_read,
            cache_write,
            turns,
            models: [(
                model.to_string(),
                ModelTokens {
                    input,
                    output,
                    cache_read,
                    cache_write,
                    turns,
                },
            )]
            .into_iter()
            .collect(),
        };
        let set = |st: &mut crate::model::AppState, sid: &str, t: TokenTotals| {
            let s = st.session_mut(sid).unwrap();
            s.panes[0].tokens.insert("a".into(), t);
            s.panes[0].context_tokens = Some(88_000);
        };
        set(
            &mut st,
            "s1",
            tok(20_000, 300_000, 4_000_000, 200_000, 812, "claude-opus-4-1"),
        );
        set(
            &mut st,
            "s3",
            tok(5_000, 40_000, 600_000, 50_000, 120, "claude-sonnet-4-5"),
        );
        set(
            &mut st,
            "rs1",
            tok(1_000, 10_000, 100_000, 10_000, 40, "claude-haiku-4-5"),
        );
        let mut all = tok(
            2_000_000,
            9_000_000,
            800_000_000,
            30_000_000,
            6_000,
            "claude-opus-5-5",
        );
        all.models.insert(
            "claude-sonnet-5-5".into(),
            ModelTokens {
                output: 3_000_000,
                ..Default::default()
            },
        );
        st.token_stats = Some(mimir_core::usage::TokenStats {
            computed_at: 0,
            windows: vec![mimir_core::usage::TokenWindow {
                days: 7,
                totals: all,
                projects: vec![mimir_core::usage::ProjectTokens {
                    name: "billing".into(),
                    tokens: ModelTokens {
                        cache_read: 500_000_000,
                        ..Default::default()
                    },
                }],
                sessions: 400,
                first_turn_sum: 400 * 55_000,
            }],
        });
        app.handle_server(crate::protocol::ServerMsg::State(st));
        let (s, buf) = render(&app, 140, 50);
        dump("usage", &s);
        // All Claude sessions: window summary, model mix and projects.
        assert!(s.contains("All Claude sessions"), "{s}");
        assert!(
            s.contains(
                "841.0M tokens · 6,000 turns · 400 sessions · 138.7k ctx/turn · 55.0k first turn"
            ),
            "{s}"
        );
        assert!(s.contains("billing 500.0M"), "{s}");
        // Pace lines: the session window runs out before its reset, the week does not.
        assert!(s.contains("+30%/h · limit in 2h 11m, before reset"), "{s}");
        let (x, y) = find(&s, "limit in").unwrap();
        assert_eq!(buf[(x, y)].fg, theme::CORAL);
        assert!(s.contains("+0.1%/h · ~71% at reset"), "{s}");
        assert!(!s.contains("No session token data yet"), "{s}");
        // Sessions card: totals, model mix, highlights and one row per session, biggest first.
        assert!(
            s.contains(
                "3 sessions · 5.3M tokens · 94% cache hits · 972 turns · ≈ 525 pages written"
            ),
            "{s}"
        );
        assert!(
            s.contains("■ opus 86%") && s.contains("■ sonnet 11%") && s.contains("■ haiku 3%"),
            "{s}"
        );
        assert!(s.contains("▲ biggest fix login 4.5M"), "{s}");
        let row = s
            .lines()
            .find(|l| l.contains("◆ fix login  ") && l.contains(" │ │ "))
            .unwrap();
        assert!(
            row.contains("shop")
                && row.contains("4.5M")
                && row.contains("4.2M")
                && row.contains("300.0k")
                && row.contains("88.0k"),
            "{row}"
        );
        let (_, y1) = find(&s, "add metrics  ").unwrap();
        let (_, y2) = find(&s, "⚙ Add rate limiting").unwrap();
        assert!(y1 < y2, "sorted by total");
        // Models card: one row per model, biggest first, with tokens and turns.
        assert!(
            s.contains(" Models ") && s.contains("tokens per model"),
            "{s}"
        );
        let orow = s.lines().find(|l| l.contains("■ opus-4-1")).expect(&s);
        assert!(orow.contains("4.5M") && orow.contains("812"), "{orow}");
        let (_, yo) = find(&s, "■ opus-4-1").unwrap();
        let (_, ys) = find(&s, "■ sonnet-4-5").unwrap();
        let (_, yh) = find(&s, "■ haiku-4-5").unwrap();
        let (_, ysess) = find(&s, " Sessions ").unwrap();
        assert!(
            yo < ys && ys < yh && yh < ysess,
            "models sorted, above sessions"
        );
        // Narrow: columns drop instead of overflowing. Short: extra rows fold into `+N more`.
        let (n, _) = render(&app, 96, 50);
        dump("usage narrow", &n);
        let row = n
            .lines()
            .find(|l| l.contains("◆ fix login") && l.contains("4.5M"))
            .expect(&n);
        assert!(row.contains("95%") && !row.contains("shop"), "{row}");
        assert!(
            n.lines()
                .any(|l| l.contains("■ opus-4-1") && l.contains("4.5M")),
            "{n}"
        );
        assert!(n.lines().all(|l| l.chars().count() <= 96), "{n}");
        let (n, _) = render(&app, 140, 30);
        dump("usage short", &n);
        assert!(n.contains("+2 more") && n.contains("◆ fix login"), "{n}");
        assert!(s.contains("claude team · max 5x"), "{s}");
        let line = s.lines().find(|l| l.contains("Current session")).unwrap();
        assert!(
            line.contains(" 34%") && line.contains("resets in 2h 14m"),
            "{line}"
        );
        let line = s
            .lines()
            .find(|l| l.contains("Current week (all models)"))
            .unwrap();
        assert!(
            line.contains(" 61%") && line.contains("resets in 3d 4h"),
            "{line}"
        );
        assert!(s.contains("updated 3m ago · HTTP 429"), "{s}");
        // A second agent gets its own card.
        assert!(s.contains(" agy "), "{s}");
        // Gauges are coloured by level; the error is red.
        let (x, y) = find(&s, "Current session").unwrap();
        let bar_x = (x..140).find(|&x| buf[(x, y)].symbol() == "█").unwrap();
        assert_eq!(buf[(bar_x, y)].fg, theme::GREEN);
        let (x, y) = find(&s, "Current week (all").unwrap();
        let bar_x = (x..140).find(|&x| buf[(x, y)].symbol() == "█").unwrap();
        assert_eq!(buf[(bar_x, y)].fg, theme::AMBER);
        let (x, y) = find(&s, "Current week (Opus)").unwrap();
        let bar_x = (x..140).find(|&x| buf[(x, y)].symbol() == "█").unwrap();
        assert_eq!(buf[(bar_x, y)].fg, theme::CORAL);
        let (x, y) = find(&s, "HTTP 429").unwrap();
        assert_eq!(buf[(x, y)].fg, theme::CORAL);
        // Sidebar row and status bar summary, coloured by the higher percentage.
        let (x, y) = find(&s, "◔ Usage  5h 34% · wk 61%").unwrap();
        assert!(x < SIDEBAR_WIDTH && y <= 2, "usage row is first ({x}, {y})");
        let status = s.lines().last().unwrap();
        let col = status
            .find(" 5h 34% · wk 61% ")
            .map(|b| status[..b].chars().count() as u16)
            .expect(status);
        assert_eq!(buf[(col + 1, 49)].fg, theme::AMBER);
    }

    #[test]
    fn board_focus_levels_render() {
        use crate::app::BoardFocus;
        let mut app = factory_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        // Background of the first board row (the inbox's "r-r3cc", where the cursor starts).
        let row_bg = |app: &App| {
            let (s, buf) = render(app, 140, 30);
            let (_, y) = find(&s, "r-r3cc")?;
            Some((buf[(SIDEBAR_WIDTH + 4, y)].bg, s))
        };
        // Sidebar level: no board cursor; the sidebar row is strongly selected.
        assert_eq!(app.board.focus, BoardFocus::Sidebar);
        let (s, buf) = render(&app, 140, 30);
        dump("board sidebar-level", &s);
        let (_, y) = find(&s, "▦ Board").unwrap();
        assert_eq!(buf[(SIDEBAR_WIDTH - 1, y)].bg, theme::SELECTED_BG);
        assert!(s.contains("into the board"), "{s}");
        let (bg, _) = row_bg(&app).unwrap();
        assert_ne!(bg, theme::SELECTED_BG, "no cursor before entering the view");
        // One enter: inside the view, the cursor row shows and the sidebar row steps back.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let (s, buf) = render(&app, 140, 30);
        dump("board content-level", &s);
        assert_eq!(buf[(SIDEBAR_WIDTH - 1, y)].bg, theme::RAISED);
        assert!(s.contains("hjkl move"), "{s}");
        let (bg, s) = row_bg(&app).unwrap();
        assert_eq!(bg, theme::SELECTED_BG, "{s}");
    }

    #[test]
    fn page_focus_render() {
        let mut app = factory_app();
        let press = |app: &mut App, c| app.handle_key(KeyEvent::new(c, KeyModifiers::NONE));
        app.sel = Some(crate::sidebar::Sel::Run("r1aaaaaa".into()));
        assert_eq!(app.screen(), Screen::Run);
        // The selected sidebar row's background and the whole screen.
        let selected = |app: &App| {
            let (s, buf) = render(app, 140, 30);
            let y = (0..30)
                .find(|&y| buf[(0, y)].symbol() == theme::ACCENT_BAR)
                .expect(&s);
            (buf[(SIDEBAR_WIDTH - 1, y)].bg, s)
        };
        let (bg, s) = selected(&app);
        assert_eq!(bg, theme::SELECTED_BG);
        assert!(s.contains("l into page") && !s.contains("h/l into"), "{s}");
        press(&mut app, KeyCode::Char('l'));
        let (bg, s) = selected(&app);
        dump("run page-focused", &s);
        assert_eq!(bg, theme::RAISED);
        assert!(s.contains("h/l worker · j/k finding"), "{s}");
        press(&mut app, KeyCode::Esc);
        assert_eq!(selected(&app).0, theme::SELECTED_BG);
    }

    #[test]
    fn sidebar_dims_while_the_keys_are_elsewhere() {
        let press = |app: &mut App, c| app.handle_key(KeyEvent::new(c, KeyModifiers::NONE));
        // The foregrounds of an unselected row's title and of a row waiting on the user.
        let colors = |app: &App, plain: &str, alert: &str| {
            let (s, buf) = render(app, 140, 40);
            let fg = |text: &str| {
                let (x, y) = (0..40)
                    .find_map(|y| {
                        let line: String =
                            (0..SIDEBAR_WIDTH).map(|x| buf[(x, y)].symbol()).collect();
                        let at = line.find(text)?;
                        Some((line[..at].chars().count() as u16, y))
                    })
                    .expect(&s);
                buf[(x, y)].fg
            };
            (fg(plain), fg(alert))
        };
        let dimmed = |c| theme::mix(c, theme::SIDEBAR, theme::SIDEBAR_AWAY_DIM);
        let check = |app: &mut App, enter: &[KeyCode], leave: KeyEvent| {
            assert!(!app.sidebar_away());
            let (plain, alert) = colors(app, "▦ Board", "Needs you");
            for &c in enter {
                app.handle_key(KeyEvent::new(c, KeyModifiers::NONE));
            }
            assert!(app.sidebar_away());
            let away = colors(app, "▦ Board", "Needs you");
            // The header pulses with the frame, which does not advance here.
            assert_eq!(away, (dimmed(plain), dimmed(alert)));
            assert_ne!(away.0, plain);
            assert_ne!(away.0, away.1);
            app.handle_key(leave);
            assert!(!app.sidebar_away());
            assert_eq!(colors(app, "▦ Board", "Needs you"), (plain, alert));
        };
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

        // A focused run page.
        let mut app = factory_app();
        app.sel = Some(crate::sidebar::Sel::Run("r1aaaaaa".into()));
        check(&mut app, &[KeyCode::Char('l')], esc);

        // The board's content level: the Board row is selected, so compare another one.
        let mut app = factory_app();
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('b'));
        let (plain, _) = colors(&app, "Needs you", "Needs you");
        press(&mut app, KeyCode::Enter);
        assert!(app.sidebar_away());
        assert_eq!(colors(&app, "Needs you", "Needs you").0, dimmed(plain));
        press(&mut app, KeyCode::Esc);
        assert_eq!(colors(&app, "Needs you", "Needs you").0, plain);

        // Typing in a pane, left with the leader.
        let mut app = app_with_state();
        assert!(!app.sidebar_away());
        let row = |app: &App| {
            let (s, buf) = render(app, 140, 40);
            let (_, y) = find(&s, "workers ").expect(&s);
            buf[(2, y)].fg
        };
        let plain = row(&app);
        app.mode = Mode::Insert;
        assert_eq!(row(&app), dimmed(plain));
        app.handle_key(app.leader.to_event());
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(row(&app), plain);
    }

    #[test]
    fn welcome_wordmark_on_empty_state() {
        let app = App::new(&crate::config::Config::default(), vec!["claude".into()]);
        let (s, _) = render(&app, 120, 30);
        dump("welcome", &s);
        assert!(s.contains(WORDMARK[0]), "{s}");
        assert!(s.contains("Welcome to mimir"), "{s}");
        // Too small for the logo: just the text.
        let (s, _) = render(&app, 60, 8);
        assert!(!s.contains(WORDMARK[0]), "{s}");
    }

    #[test]
    fn sidebar_selection_is_bold_with_accent_and_spacing() {
        let app = app_with_state();
        let (lines, sel) = sidebar_lines(&app, SIDEBAR_WIDTH);
        assert_eq!(lines[0].width(), 0, "blank line on top");
        let sel = sel.expect("a selection");
        let text: String = lines[sel]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            text.contains("fix login"),
            "selection index skips spacer lines: {text:?}"
        );
        assert!(text.starts_with(theme::ACCENT_BAR), "{text:?}");
        assert_eq!(lines[sel].style.bg, Some(theme::SELECTED_BG));
        // A blank spacer before every project header after the first.
        for (i, l) in lines.iter().enumerate().skip(2) {
            let t: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
            if t.contains("── api") {
                assert_eq!(lines[i - 1].width(), 0, "spacer before {t:?}");
            }
        }
        // And on screen the selected row is highlighted across the sidebar.
        let (s, buf) = render(&app, 120, 30);
        let (_, y) = find(&s, "fix login").unwrap();
        assert_eq!(buf[(0, y)].symbol(), theme::ACCENT_BAR);
        assert_eq!(buf[(SIDEBAR_WIDTH - 1, y)].bg, theme::SELECTED_BG);
    }

    fn factory_app() -> App {
        let mut st = crate::sidebar::tests::factory_state();
        st.ui.selected_session = Some("s1".into());
        crate::app::tests::app_with(st)
    }

    fn dump(name: &str, s: &str) {
        if std::env::var_os("MIMIR_DUMP_RENDER").is_some() {
            println!("===== {name} =====\n{s}");
        }
    }

    #[test]
    fn sidebar_with_runs() {
        let app = factory_app();
        let (s, buf) = render(&app, 140, 40);
        dump("sidebar", &s);
        assert!(s.contains("▦ Board"), "{s}");
        assert!(s.contains("── Needs you (2)"), "{s}");
        assert!(s.contains("── shop (5)"), "{s}");
        assert!(s.contains("workers 2/3"), "{s}");
        let line = s.lines().find(|l| l.contains("Add rate limiting")).unwrap();
        assert!(line.contains("build"), "{line}");
        let old = s
            .lines()
            .find(|l| l.contains("Old run"))
            .expect("landed run shown");
        assert!(old.contains('✓'), "{old}");
        // Needs-you rows are amber.
        let (x, y) = find(&s, "◆ Metrics PR").unwrap();
        assert_eq!(buf[(x, y)].fg, theme::AMBER);
    }

    #[test]
    fn sidebar_with_recent() {
        use crate::model::RecentRef;
        let mut st = crate::sidebar::tests::factory_state();
        st.ui.selected_session = Some("s1".into());
        st.ui.recent = vec![
            RecentRef::Run("r1aaaaaa".into()),
            RecentRef::Session("s1".into()),
        ];
        let app = crate::app::tests::app_with(st);
        let (s, buf) = render(&app, 140, 40);
        dump("sidebar recent", &s);
        let at = |needle: &str| find(&s, needle).unwrap_or_else(|| panic!("{needle}: {s}"));
        let (rx, ry) = at("Recent (2)");
        assert!(at("Needs you (2)").1 < ry, "{s}");
        assert!(ry < at("shop (5)").1, "{s}");
        // Quiet header, unlike the pulsing "Needs you".
        assert_eq!(buf[(rx, ry)].fg, theme::MUTED);
        // The copies render like the main rows.
        let rows =
            |needle: &str| -> Vec<&str> { s.lines().filter(|l| l.contains(needle)).collect() };
        let runs = rows("Add rate limiting");
        assert_eq!(runs.len(), 2, "{s}");
        // Same sidebar text, ignoring the selection bar in the gutter.
        let side = |l: &str| -> String { l.split('│').next().unwrap().chars().skip(1).collect() };
        assert_eq!(side(runs[0]), side(runs[1]), "{s}");
        assert!(runs[0].contains("build"), "{s}");
        let sess = rows("fix login");
        assert_eq!(sess.len(), 2, "{s}");
        assert_eq!(side(sess[0]), side(sess[1]), "{s}");
    }

    #[test]
    fn run_screen_shows_agent_question() {
        use crate::factory::{AgentQuestion, AskKind};
        let mut app = factory_app();
        let run = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap();
        let pane = run.workers[0].pane_id.clone();
        run.agent_questions.push(AgentQuestion {
            pane_id: pane,
            kind: AskKind::Stopped,
            text: "Should the limiter share one bucket per client or one per route? Both fit the plan ENDOFQUESTION".into(),
            options: vec!["per client".into(), "per route".into()],
            at: 100,
        });
        app.handle_server(crate::protocol::ServerMsg::FocusRun {
            run_id: "r1aaaaaa".into(),
        });
        let (s, _) = render(&app, 100, 40);
        dump("run-question", &s);
        for needle in [
            "worker-1 asks",
            "ENDOFQUESTION",
            "a) per client",
            "b) per route",
            "answer",
            "go to pane",
            "question",
        ] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }
        assert!(!s.contains("went idle without reporting"), "{s}");
    }

    #[test]
    fn run_screen_shows_syna_reviewer_and_failure() {
        use crate::factory::{Blocker, RunReviewer, Stage};
        let mut app = factory_app();
        let run = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap();
        run.reviewer = RunReviewer::Syna;
        run.skip_review = false;
        run.stage = Stage::Review;
        run.findings.clear();
        run.syna.status = "round 1: reviewing 3 files ENDOFSTATUS".into();
        app.handle_server(crate::protocol::ServerMsg::FocusRun {
            run_id: "r1aaaaaa".into(),
        });
        let (s, _) = render(&app, 120, 40);
        dump("run-syna", &s);
        for needle in ["Reviewer", "· syna", "ENDOFSTATUS", "(syna)"] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }
        let run = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap();
        run.blocker = Some(Blocker::Escalation);
        run.syna.error = Some("syna unreachable".into());
        let (s, _) = render(&app, 140, 40);
        dump("run-syna-failed", &s);
        assert!(s.contains("syna review failed: syna unreachable"), "{s}");
        assert!(!s.contains("still blocking after round"), "{s}");
    }

    #[test]
    fn approve_findings_modal_renders() {
        use crate::factory::{Blocker, Finding, Severity, Stage};
        let mut app = factory_app();
        let run = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap();
        run.stage = Stage::Review;
        run.review_round = 1;
        run.blocker = Some(Blocker::Findings);
        run.findings = vec![
            Finding {
                id: "f1".into(),
                severity: Severity::Blocking,
                worker: None,
                file: Some("src/a.rs".into()),
                line: Some(7),
                text: "NEEDLEONE first line\nsecond\n\nthird paragraph LATERLINE".into(),
                round: 1,
                overridden: false,
                sent: false,
                repeat_of: None,
                level: None,
                muted: false,
            },
            Finding {
                id: "f2".into(),
                severity: Severity::Nit,
                worker: None,
                file: None,
                line: None,
                text: "NEEDLETWO".into(),
                round: 1,
                overridden: false,
                sent: false,
                repeat_of: None,
                level: None,
                muted: false,
            },
        ];
        app.modal = Some(Modal::ApproveFindings {
            run_id: "r1aaaaaa".into(),
            items: vec![("f1".into(), true), ("f2".into(), false)],
            cursor: 0,
            detail: None,
        });
        let (s, _) = render(&app, 120, 40);
        dump("approve-findings", &s);
        for needle in [
            "Review findings (round 1)",
            "[x] major",
            "src/a.rs:7 NEEDLEONE first line",
            "[ ] nit",
            "NEEDLETWO",
            "space toggle · v view",
        ] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }
        assert!(!s.contains("second"), "{s}");

        // Full view of the first finding: later lines of its text show up.
        let Some(Modal::ApproveFindings { detail, .. }) = &mut app.modal else {
            unreachable!()
        };
        *detail = Some(0);
        let (s, _) = render(&app, 120, 40);
        dump("approve-findings-detail", &s);
        for needle in [
            "Finding 1/2 (round 1)",
            "[x] major blocking · src/a.rs:7",
            "NEEDLEONE first line",
            "second",
            "j/k scroll",
        ] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }
        assert!(!s.contains("NEEDLETWO"), "{s}");
    }

    #[test]
    fn long_intake_questions_wrap() {
        let mut app = factory_app();
        let long = "Should the export command read its column list from the config file checked into the project, \
                    or take a template path given by the user and look the columns up from there? ENDOFQUESTION";
        let run = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r2bbbbbb")
            .unwrap();
        run.questions[0].text = long.into();
        run.questions[0].options[1] =
            "a template path given by the user, resolved relative to the project folder ENDOFOPTION"
                .into();
        app.handle_server(crate::protocol::ServerMsg::FocusRun {
            run_id: "r2bbbbbb".into(),
        });
        let (s, _) = render(&app, 100, 40);
        dump("intake-long", &s);
        for needle in ["ENDOFQUESTION", "ENDOFOPTION", "Which pages first?"] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }
    }

    #[test]
    fn board_shows_shown_round_and_halt_label() {
        use crate::sidebar::Sel;
        use mimir_core::factory::ReviewHalt;
        let mut app = factory_app();
        app.max_rounds = 3;
        let r = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap();
        r.review_round = 8;
        r.round_base = 5;
        app.sel = Some(Sel::Board);
        for v in ['1', '2'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(v), KeyModifiers::NONE));
            let (s, _) = render(&app, 140, 40);
            assert!(!s.contains("8/3"), "{s}");
        }
        let (s, _) = render(&app, 140, 40);
        assert!(s.contains("round 3/3"), "{s}");
        let r = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap();
        r.review_halt = Some(ReviewHalt::Stalled);
        r.blocker = Some(mimir_core::factory::Blocker::Gate);
        let (s, _) = render(&app, 140, 40);
        assert!(s.contains("stalled"), "{s}");
        assert!(!s.contains("round 3/3"), "{s}");
    }

    #[test]
    fn factory_screens_render() {
        use crate::sidebar::Sel;
        let mut app = factory_app();
        let open = |app: &mut App, id: &str| {
            app.handle_server(crate::protocol::ServerMsg::FocusRun { run_id: id.into() });
        };

        open(&mut app, "r1aaaaaa");
        let (s, _) = render(&app, 140, 40);
        dump("run", &s);
        for needle in [
            "r-r1aa",
            "Add rate limiting",
            "Intake",
            "Create PR",
            "worker-1",
            "Limiter middleware",
            "+120",
            "60%",
            "round 1/3",
            "Limiter is not",
            "Setup",
            "Missing test",
            "Activity",
            "planned 2 tasks",
            "options",
        ] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }

        open(&mut app, "r2bbbbbb");
        let (s, _) = render(&app, 140, 40);
        dump("intake", &s);
        for needle in [
            "Follow the OS setting?",
            "no, toggle only",
            "Which pages first?",
            "What it figured out",
            "web/theme.ts",
            "Original request",
            "let it assume",
        ] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }

        open(&mut app, "r3cccccc");
        let (s, _) = render(&app, 140, 40);
        dump("gate", &s);
        for needle in [
            "Add request metrics",
            "Adds metrics.",
            "Checks",
            "Tests",
            "2 warnings",
            "DB migration",
            "Changed files",
            "src/worker-1.rs",
            "approve & create PR",
        ] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }

        // A local-merge run: approve merges, no draft, the panel is the merge commit.
        let r = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r3cccccc")
            .unwrap();
        r.target = crate::factory::Target::LocalMerge;
        r.base = "main".into();
        let (s, _) = render(&app, 140, 40);
        dump("gate local merge", &s);
        for needle in ["approve & merge into main", "Merge commit", "edit message"] {
            assert!(s.contains(needle), "{needle}\n{s}");
        }
        assert!(!s.contains("  draft") && !s.contains("Pull request"), "{s}");

        app.set_focus_target("r1aaaaaa".into());
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE));
        assert_eq!(app.sel, Some(Sel::Board));
        for (v, needles) in [
            (
                '1',
                &["Queued", "Intake", "Build", "Create PR", "r-r2bb"][..],
            ),
            (
                '2',
                &[
                    "Needs you",
                    "ready to merge",
                    "questions",
                    "Runs",
                    "round 1/3",
                ][..],
            ),
            ('3', &["Timeline", "waiting on you", "now"][..]),
            (
                '4',
                &[
                    "Worker lanes",
                    "orchestrator",
                    "reviewer",
                    "slot 1",
                    "Limiter middleware",
                ][..],
            ),
        ] {
            app.handle_key(KeyEvent::new(KeyCode::Char(v), KeyModifiers::NONE));
            let (s, _) = render(&app, 140, 40);
            dump(&format!("board {v}"), &s);
            for needle in needles {
                assert!(s.contains(needle), "view {v}: {needle}\n{s}");
            }
        }
        // Small terminals don't panic.
        for (w, h) in [(40, 10), (20, 5), (60, 3)] {
            for v in ['1', '2', '3', '4'] {
                app.handle_key(KeyEvent::new(KeyCode::Char(v), KeyModifiers::NONE));
                render(&app, w, h);
            }
            for id in ["r1aaaaaa", "r2bbbbbb", "r3cccccc"] {
                open(&mut app, id);
                render(&app, w, h);
            }
            app.set_focus_target("r1aaaaaa".into());
            app.run_action(Action::GotoBoard);
        }
    }

    #[test]
    fn new_run_in_place_renders() {
        let mut app = factory_app();
        let repo = std::env::temp_dir()
            .join(format!("mimir-inplace-render-{}", std::process::id()))
            .join("shop");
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
        git(&["init", "-q", "-b", "dev"]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        app.state.projects[0].path = repo.clone();
        let k = |c| KeyEvent::new(c, KeyModifiers::NONE);
        app.handle_key(k(KeyCode::Char('N')));
        app.handle_key(k(KeyCode::Enter)); // project
        app.handle_key(k(KeyCode::Up)); // Kind
        app.handle_key(k(KeyCode::Left)); // Builder request
        let (s, _) = render(&app, 140, 40);
        dump("new run workspace (branch)", &s);
        assert!(
            s.contains("New: shop")
                && s.contains("work directly in shop on dev")
                && s.contains("merge into main locally"),
            "{s}"
        );
        app.handle_key(k(KeyCode::Down)); // Workspace
        app.handle_key(k(KeyCode::Right)); // in place: no target choice
        let (s, _) = render(&app, 140, 40);
        dump("new run in-place", &s);
        assert!(
            s.contains("commit on dev in shop (no merge, no PR)")
                && !s.contains("merge into main locally"),
            "{s}"
        );
    }

    #[test]
    fn gate_in_place_labels() {
        let mut app = factory_app();
        let r = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r3cccccc")
            .unwrap();
        r.target = crate::factory::Target::LocalMerge;
        r.in_place = true;
        r.base = "dev".into();
        app.handle_server(crate::protocol::ServerMsg::FocusRun {
            run_id: "r3cccccc".into(),
        });
        let (s, _) = render(&app, 140, 40);
        dump("gate in place", &s);
        assert!(
            s.contains("approve & commit on dev")
                && s.contains("Commit")
                && !s.contains("Merge commit"),
            "{s}"
        );
    }

    #[test]
    fn factory_modals_render() {
        let mut app = factory_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        let (s, _) = render(&app, 140, 40);
        dump("palette", &s);
        assert!(
            s.contains("Runs") && s.contains("Commands") && s.contains("r-r3cc"),
            "{s}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let k = |c| KeyEvent::new(c, KeyModifiers::NONE);
        app.handle_key(k(KeyCode::Char('N')));
        let (s, _) = render(&app, 140, 40);
        dump("new project", &s);
        assert!(s.contains("New: project") && s.contains("shop"), "{s}");
        app.handle_key(k(KeyCode::Enter));
        app.handle_key(k(KeyCode::Up)); // Kind
        app.handle_key(k(KeyCode::Left)); // Builder request
        let (s, _) = render(&app, 140, 40);
        dump("new run form", &s);
        assert!(
            s.contains("New: shop")
                && s.contains("Builder request")
                && s.contains("new worktree")
                && !s.contains("work directly")
                && s.contains("merge into main locally")
                && s.contains("Describe the change, or paste a Linear issue key / URL."),
            "{s}"
        );
        app.handle_key(k(KeyCode::Down)); // Target
        app.handle_key(k(KeyCode::Down)); // Review
        app.handle_key(k(KeyCode::Right)); // skip
        app.handle_key(k(KeyCode::Down)); // Request
        app.handle_paste("line one\nline two");
        let (s, _) = render(&app, 140, 40);
        dump("new run", &s);
        assert!(
            s.contains("line one")
                && s.contains("line two")
                && s.contains("ctrl-s / alt-enter submit"),
            "{s}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_server(crate::protocol::ServerMsg::FocusRun {
            run_id: "r3cccccc".into(),
        });
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        let (s, _) = render(&app, 140, 40);
        dump("edit pr", &s);
        assert!(
            s.contains("Edit pull request") && s.contains("Title: Add request metrics"),
            "{s}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        let (s, _) = render(&app, 140, 60);
        dump("help", &s);
        assert!(
            s.contains("Create PR (gate)  (this screen)")
                && s.contains("Approve (create the PR, or merge locally)"),
            "{s}"
        );
        for c in "approve".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let (s, _) = render(&app, 140, 60);
        dump("help filtered", &s);
        assert!(
            s.contains("/ approve") && s.contains("Approve (create the PR, or merge locally)"),
            "{s}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.modal = Some(Modal::Text {
            title: "Diff".into(),
            lines: vec!["+added".into(), "-removed".into()],
            scroll: 0,
        });
        let (s, buf) = render(&app, 140, 40);
        let (x, y) = find(&s, "+added").unwrap();
        assert_eq!(buf[(x, y)].fg, theme::GREEN);
    }

    #[test]
    fn plan_renders() {
        use crate::factory::{Task, TaskStatus, Worker};
        let mut app = factory_app();
        let r = app
            .state
            .runs
            .iter_mut()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap();
        let mut w1 = r.workers.first().cloned().unwrap_or_else(|| {
            serde_json::from_str(r#"{"id":"w1","name":"worker-1","pane_id":"p1"}"#).unwrap()
        });
        let mut w2: Worker = w1.clone();
        w1.id = "w1".into();
        w1.name = "worker-1".into();
        w2.id = "w2".into();
        w2.name = "worker-2".into();
        w1.task_ids = vec!["t1".into()];
        w2.task_ids = vec!["t2".into()];
        r.workers = vec![w1, w2];
        r.tasks = vec![
            Task {
                id: "t1".into(),
                title: "Fix the crash on empty input".into(),
                detail: "Guard the parser against empty input.".into(),
                files: vec!["src/parse.rs".into()],
                worker: Some("w1".into()),
                status: TaskStatus::Done,
            },
            Task {
                id: "t2".into(),
                title: "Document it".into(),
                detail: "Write the docs section.".into(),
                files: vec!["docs/parse.md".into()],
                worker: Some("w2".into()),
                status: TaskStatus::InProgress,
            },
        ];
        app.modal = Some(Modal::Plan {
            run_id: "r1aaaaaa".into(),
            scroll: 0,
        });
        let (s, _) = render(&app, 120, 40);
        dump("plan", &s);
        for needle in [
            "Fix the crash on empty input",
            "Document it",
            "src/parse.rs",
            "Guard the parser against empty input.",
            "worker-1",
            "worker-2",
            "1/2 tasks done",
        ] {
            assert!(s.contains(needle), "missing {needle:?}\n{s}");
        }
    }

    #[test]
    fn follow_up_renders() {
        use crate::factory::{PendingPlan, PlannedTask};
        let mut app = factory_app();
        let plan = PendingPlan {
            tasks: vec![
                PlannedTask {
                    title: "Fix the crash on empty input".into(),
                    detail: "Guard the parser against empty input.\nMore detail.".into(),
                    files: vec!["src/parse.rs".into(), "tests/parse.rs".into()],
                    worker: Some(1),
                    model: Some("sonnet".into()),
                    effort: None,
                },
                PlannedTask {
                    title: "Document it".into(),
                    detail: String::new(),
                    files: vec![],
                    worker: None,
                    model: None,
                    effort: None,
                },
            ],
            at: 0,
        };
        for id in ["r1aaaaaa", "r3cccccc"] {
            let r = app.state.runs.iter_mut().find(|r| r.id == id).unwrap();
            r.pending_plan = Some(plan.clone());
            app.handle_server(crate::protocol::ServerMsg::FocusRun { run_id: id.into() });
            let (s, _) = render(&app, 140, 40);
            dump(&format!("follow-up banner {id}"), &s);
            for needle in [
                "◆ Follow-up plan",
                "proposed 2 more task(s)",
                "Fix the crash on empty input",
                "Document it",
                "w1",
                "respond",
            ] {
                assert!(s.contains(needle), "{needle}\n{s}");
            }
            app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
            let (s, _) = render(&app, 140, 40);
            dump(&format!("follow-up modal {id}"), &s);
            for needle in [
                "Follow-up plan: r-",
                "proposed 2 more task(s)",
                "w1",
                "Fix the crash on empty input",
                "sonnet",
                "src/parse.rs, tests/parse.rs",
                "Guard the parser against empty input.",
                "Document it",
                "confirm",
                "decline",
            ] {
                assert!(s.contains(needle), "{needle}\n{s}");
            }
            assert!(!s.contains("More detail."), "{s}");
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            render(&app, 40, 10);
            render(&app, 80, 24);
        }
        for id in ["r2bbbbbb", "r1aaaaaa"] {
            let r = app.state.runs.iter_mut().find(|r| r.id == id).unwrap();
            r.pending_plan = None;
            app.handle_server(crate::protocol::ServerMsg::FocusRun { run_id: id.into() });
            let (s, _) = render(&app, 140, 40);
            assert!(!s.contains("Follow-up plan"), "{s}");
        }
    }

    #[test]
    fn help_lines_filter() {
        let app = factory_app();
        let text = |q: &str| -> Vec<String> {
            help_lines(&app, q).iter().map(|l| l.to_string()).collect()
        };
        let all = text("");
        assert!(
            all.iter().any(|l| l == "Global")
                && all
                    .iter()
                    .any(|l| l.contains("Detach (agents keep running)"))
        );
        let hits = text("APPROVE");
        assert!(
            hits.iter()
                .any(|l| l.contains("Approve (create the PR, or merge locally)")),
            "{hits:?}"
        );
        assert!(
            !hits
                .iter()
                .any(|l| l.contains("Detach (agents keep running)")),
            "{hits:?}"
        );
        // Sections without a matching row are dropped, and so is the leader intro.
        assert!(
            !hits.iter().any(|l| l == "Usage" || l.starts_with("Leader")),
            "{hits:?}"
        );
        assert!(hits.len() < all.len());
        // Terms match across the section title, keys and description.
        let multi = text("gate approve");
        assert!(
            multi.iter().any(|l| l.starts_with("Create PR (gate)")),
            "{multi:?}"
        );
        assert!(
            multi.iter().any(|l| l.contains("Approve (create the PR")),
            "{multi:?}"
        );
        assert_eq!(text("zzqxj"), vec![r#"No keys match "zzqxj""#.to_string()]);
    }

    #[test]
    fn footer_lists_screen_keys() {
        let mut app = factory_app();
        app.handle_server(crate::protocol::ServerMsg::FocusRun {
            run_id: "r2bbbbbb".into(),
        });
        let f = footer_hint(&app);
        assert!(
            f.contains("M-Enter submit") && f.contains("a-f pick") && f.contains("S-BS reject"),
            "{f}"
        );
        app.handle_server(crate::protocol::ServerMsg::FocusRun {
            run_id: "r1aaaaaa".into(),
        });
        let f = footer_hint(&app);
        assert!(
            f.contains("1-9 worker") && f.contains("x override") && f.contains("X abort"),
            "{f}"
        );
    }

    #[test]
    fn modals_render() {
        let mut app = app_with_state();
        app.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE));
        let (s, _) = render(&app, 120, 30);
        assert!(s.contains("New: project"), "{s}");
        assert!(s.contains("Enter choose · Esc cancel"), "{s}");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let (s, _) = render(&app, 120, 30);
        dump("new session form", &s);
        assert!(
            s.contains("New: shop")
                && s.contains("Normal session")
                && s.contains("Builder request")
                && s.contains("Title")
                && s.contains("Worktree")
                && s.contains("claude"),
            "{s}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        let (s, _) = render(&app, 120, 40);
        assert!(s.contains("Fuzzy session switcher"), "{s}");
    }
}
