//! The board (overview): 1 kanban, 2 pipeline rows + inbox (default), 3 timeline,
//! 4 worker lanes.

use super::common::{dot_track, panel, short_id, sparkline, title, truncate};
use crate::app::{App, BoardFocus, TIMELINE_ZOOMS};
use crate::factory::{Run, Stage};
use crate::keymap::Action;
use crate::model::now_secs;
use crate::runs::{self, attention_reason, clock, fmt_elapsed};
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub const VIEW_NAMES: [&str; 4] = ["kanban", "pipeline", "timeline", "lanes"];

pub fn draw(f: &mut Frame, app: &App, area: Rect) {
    let [head, body] = Layout::vertical([Constraint::Length(2), Constraint::Min(3)]).areas(area);
    draw_header(f, app, head);
    match app.factory.view {
        1 => draw_kanban(f, app, body),
        3 => draw_timeline(f, app, body),
        4 => draw_lanes(f, app, body),
        _ => draw_pipeline(f, app, body),
    }
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    // The active view tab is subtle while the sidebar has the keys, solid inside the view.
    let focus = app.board.focus;
    let mut spans = vec![
        Span::styled(" Board ", theme::bold(theme::TEXT)),
        Span::raw(" "),
    ];
    for (i, name) in VIEW_NAMES.iter().enumerate() {
        let n = i as u8 + 1;
        let active = app.factory.view == n || (app.factory.view == 0 && n == 2);
        let key = super::common::key_of(app, Action::BoardView(n));
        if active && focus == BoardFocus::Sidebar {
            spans.push(Span::styled(
                format!(" {key} {name} "),
                theme::bold(theme::BLUE).bg(theme::RAISED),
            ));
        } else if active {
            spans.push(Span::styled(
                format!(" {key} {name} "),
                theme::bold(theme::BG).bg(theme::BLUE),
            ));
        } else {
            spans.push(Span::styled(format!(" {key} "), theme::kbd()));
            spans.push(Span::styled(format!(" {name} "), theme::muted()));
        }
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(
        format!(
            "  filter: {} ({})",
            runs::filter_label(&app.state),
            super::common::key_of(app, Action::BoardFilter)
        ),
        Style::default().fg(if app.factory.needs_me_only {
            theme::AMBER
        } else {
            theme::MUTED
        }),
    ));
    spans.push(Span::styled(
        format!(
            "   workers {}/{}",
            app.state.busy_slots(),
            app.worker_slots()
        ),
        theme::muted(),
    ));
    f.render_widget(Line::from(spans), Rect { height: 1, ..area });
}

/// Is the keyboard inside the view (so its cursor and focused panel show)?
fn inside(app: &App) -> bool {
    app.board.focus == BoardFocus::Content
}

/// Highlight the cursor row; only drawn while navigating inside the view.
fn select_row(f: &mut Frame, app: &App, row: Rect) {
    if inside(app) {
        f.buffer_mut()
            .set_style(row, Style::default().bg(theme::SELECTED_BG));
    }
}

// ---- 1: kanban ----

fn draw_kanban(f: &mut Frame, app: &App, area: Rect) {
    let cols = runs::kanban(&app.state);
    let rects =
        Layout::horizontal(vec![Constraint::Ratio(1, cols.len() as u32); cols.len()]).split(area);
    for (ci, (col, rect)) in cols.iter().zip(rects.iter()).enumerate() {
        let focused = ci == app.board.col && inside(app);
        let block = panel(
            Line::from(vec![
                title(Stage::BOARD[ci].label()),
                Span::styled(format!("{} ", col.len()), theme::muted()),
            ]),
            focused,
        );
        let inner = block.inner(*rect);
        f.render_widget(block, *rect);
        let w = inner.width as usize;
        let per = 4u16;
        let visible = (inner.height / per).max(1) as usize;
        let cur = if focused {
            app.board.cursor.min(col.len().saturating_sub(1))
        } else {
            usize::MAX
        };
        let offset = if focused && cur >= visible {
            cur + 1 - visible
        } else {
            0
        };
        for (k, r) in col.iter().enumerate().skip(offset).take(visible) {
            let y = inner.y + ((k - offset) as u16) * per;
            let card = Rect {
                y,
                height: (per - 1).min(inner.bottom().saturating_sub(y)),
                ..inner
            };
            if k == cur {
                select_row(f, app, card);
            }
            let proj = app
                .state
                .project(&r.project_id)
                .map(|p| p.name.as_str())
                .unwrap_or("?");
            let lines = [
                Line::from(vec![
                    {
                        let (g, c) = theme::run_dot(r, app.frame);
                        Span::styled(format!("{g} "), Style::default().fg(c))
                    },
                    short_id(r),
                    Span::styled(
                        format!(" {}", r.label()),
                        Style::default().fg(theme::run_color(r)),
                    ),
                ]),
                Line::from(Span::styled(
                    truncate(&r.title, w),
                    theme::bold(theme::TEXT),
                )),
                Line::from(Span::styled(
                    truncate(
                        &format!("{proj} · {}", fmt_elapsed(r.elapsed(now_secs()))),
                        w,
                    ),
                    theme::muted(),
                )),
            ];
            for (i, l) in lines.into_iter().enumerate() {
                let row = Rect {
                    y: card.y + i as u16,
                    height: 1,
                    ..card
                };
                if row.y < inner.bottom() {
                    f.render_widget(l, row);
                }
            }
        }
        if col.is_empty() {
            f.render_widget(
                Line::from(Span::styled("—", theme::dim())),
                Rect { height: 1, ..inner },
            );
        }
    }
}

// ---- 2: pipeline rows + inbox ----

fn run_row(app: &App, r: &Run, width: usize, inbox: bool) -> Line<'static> {
    let now = now_secs();
    let proj = app
        .state
        .project(&r.project_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "?".into());
    let mut tail: Vec<Span> = vec![];
    if inbox {
        tail.push(Span::styled(
            format!(" {} ", attention_reason(r)),
            Style::default().fg(theme::alert_color(r)),
        ));
        tail.push(Span::styled(format!(" {proj} "), theme::muted()));
        tail.push(Span::styled(
            format!(
                " waiting {}",
                fmt_elapsed(now.saturating_sub(r.stage_since()))
            ),
            theme::muted(),
        ));
    } else {
        tail.push(Span::styled(format!(" {proj:<10} "), theme::muted()));
        tail.extend(dot_track(r, app.frame));
        {
            // A halted run shows its halt (in the status column at the gate) instead of a counter.
            let round = if runs::active_halt(r).is_some() {
                " ".repeat(16)
            } else if let Some(h) = runs::shown_halt(r, app.max_rounds) {
                format!("  {:<14}", h.label())
            } else if r.shown_round() > 0 {
                format!(
                    "  {:<14}",
                    format!("round {}/{}", r.shown_round(), app.max_rounds)
                )
            } else {
                " ".repeat(16)
            };
            tail.push(Span::styled(round, theme::muted()));
        }
        tail.push(Span::styled(
            format!("  {:>6}", fmt_elapsed(r.elapsed(now))),
            theme::muted(),
        ));
        let total = r.token_total().total();
        tail.push(Span::styled(
            if total == 0 {
                " ".repeat(8)
            } else {
                format!("  {:>6}", mimir_core::usage::fmt_tokens(total))
            },
            theme::muted(),
        ));
        tail.push(Span::styled(
            format!("  {:<14}", r.label()),
            Style::default().fg(theme::run_color(r)),
        ));
    }
    let tail_w: usize = tail.iter().map(|s| s.content.chars().count()).sum();
    let head_w = 5 + r.short_id().chars().count();
    let room = width.saturating_sub(head_w + tail_w);
    let t = truncate(&r.title, room);
    let pad = room.saturating_sub(t.chars().count());
    let (glyph, glyph_color) = theme::run_dot(r, app.frame);
    let mut spans = vec![
        Span::styled(format!(" {glyph}"), Style::default().fg(glyph_color)),
        Span::raw(" "),
        short_id(r),
        Span::raw("  "),
        Span::styled(t, theme::text()),
        Span::raw(" ".repeat(pad)),
    ];
    spans.extend(tail);
    Line::from(spans)
}

fn draw_pipeline(f: &mut Frame, app: &App, area: Rect) {
    let (inbox, rows) = runs::pipeline_items(&app.state, app.show_archived);
    let inbox_h = (inbox.len() as u16 + 2).max(3).min(area.height / 2);
    let [top, bottom] =
        Layout::vertical([Constraint::Length(inbox_h), Constraint::Min(3)]).areas(area);
    let cur = app
        .board
        .cursor
        .min((inbox.len() + rows.len()).saturating_sub(1));

    let block = panel(
        Line::from(vec![
            Span::styled(" Needs you ", theme::bold(theme::AMBER)),
            Span::styled(format!("{} ", inbox.len()), theme::muted()),
        ]),
        inside(app) && cur < inbox.len(),
    );
    let inner = block.inner(top);
    f.render_widget(block, top);
    if inbox.is_empty() {
        f.render_widget(
            Line::from(Span::styled("Nothing needs you.", theme::muted())),
            inner,
        );
    }
    let offset = if cur < inbox.len() && cur >= inner.height as usize {
        cur + 1 - inner.height as usize
    } else {
        0
    };
    for (k, r) in inbox
        .iter()
        .enumerate()
        .skip(offset)
        .take(inner.height as usize)
    {
        let row = Rect {
            y: inner.y + (k - offset) as u16,
            height: 1,
            ..inner
        };
        if k == cur {
            select_row(f, app, row);
        }
        f.render_widget(run_row(app, r, row.width as usize, true), row);
    }

    let block = panel(
        Line::from(vec![
            title("Runs"),
            Span::styled(format!("{} ", rows.len()), theme::muted()),
        ]),
        inside(app) && cur >= inbox.len(),
    );
    let inner = block.inner(bottom);
    f.render_widget(block, bottom);
    if rows.is_empty() {
        let msg = format!(
            "No runs. {} for a new builder session.",
            super::common::key_of(app, Action::New)
        );
        f.render_widget(Line::from(Span::styled(msg, theme::muted())), inner);
    }
    let h = inner.height as usize;
    let rc = cur.checked_sub(inbox.len());
    let offset = match rc {
        Some(c) if c >= h => c + 1 - h,
        _ => 0,
    };
    for (k, r) in rows.iter().enumerate().skip(offset).take(h) {
        let row = Rect {
            y: inner.y + (k - offset) as u16,
            height: 1,
            ..inner
        };
        if rc == Some(k) {
            select_row(f, app, row);
        }
        f.render_widget(run_row(app, r, row.width as usize, false), row);
    }
}

// ---- 3: timeline ----

/// The stage a run was in at time `t` (None before it was created / after it finished).
fn stage_at(r: &Run, t: u64, now: u64) -> Option<Stage> {
    if t < r.created_at || t > now {
        return None;
    }
    let (stage, since) = r
        .stage_times
        .iter()
        .rev()
        .find(|(_, ts)| *ts <= t)
        .copied()?;
    if stage.is_finished() && t > since {
        return None;
    }
    Some(stage)
}

fn draw_timeline(f: &mut Frame, app: &App, area: Rect) {
    let now = now_secs();
    let window = TIMELINE_ZOOMS[app.board.zoom.min(TIMELINE_ZOOMS.len() - 1)];
    let end = now.saturating_sub(app.board.offset) + window / 8;
    let start = end.saturating_sub(window);
    let list = runs::timeline_runs(&app.state, now);
    let block = panel(
        Line::from(vec![
            title("Timeline"),
            Span::styled(
                format!(
                    "{}–{} · window {} ",
                    clock(start),
                    clock(end),
                    fmt_elapsed(window)
                ),
                theme::muted(),
            ),
        ]),
        inside(app),
    );
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 3 || inner.width < 30 {
        return;
    }
    let label_w = 26u16.min(inner.width / 3);
    let bar_x = inner.x + label_w;
    let bar_w = inner.width - label_w;
    let col_t = |x: u16| start + (window * x as u64) / bar_w.max(1) as u64;
    let now_col =
        (now >= start && now <= end).then(|| ((now - start) * bar_w as u64 / window.max(1)) as u16);

    // Axis with a tick every quarter.
    let mut axis = vec![Span::raw(" ".repeat(label_w as usize))];
    let mut used = 0usize;
    for q in 0..4u16 {
        let x = q * bar_w / 4;
        let s = clock(col_t(x));
        if (x as usize) >= used {
            axis.push(Span::raw(" ".repeat(x as usize - used)));
            axis.push(Span::styled(format!("╵{s}"), theme::dim()));
            used = x as usize + s.chars().count() + 1;
        }
    }
    f.render_widget(Line::from(axis), Rect { height: 1, ..inner });

    let rows_h = inner.height.saturating_sub(2) as usize;
    let cur = app.board.cursor.min(list.len().saturating_sub(1));
    let offset = if cur >= rows_h { cur + 1 - rows_h } else { 0 };
    for (k, r) in list.iter().enumerate().skip(offset).take(rows_h) {
        let y = inner.y + 1 + (k - offset) as u16;
        let row = Rect {
            y,
            height: 1,
            ..inner
        };
        if k == cur {
            select_row(
                f,
                app,
                Rect {
                    width: label_w,
                    ..row
                },
            );
        }
        let label = Line::from(vec![
            short_id(r),
            Span::styled(
                format!(
                    " {}",
                    truncate(
                        &r.title,
                        (label_w as usize).saturating_sub(r.short_id().len() + 2)
                    )
                ),
                theme::text(),
            ),
        ]);
        f.render_widget(
            label,
            Rect {
                width: label_w,
                ..row
            },
        );
        let buf = f.buffer_mut();
        for x in 0..bar_w {
            let t = col_t(x);
            let Some(stage) = stage_at(r, t, now) else {
                continue;
            };
            let waiting = stage == Stage::Gate || (r.needs_you() && t >= r.stage_since());
            let (ch, color) = if waiting {
                (
                    "╱",
                    if stage != Stage::Gate && r.stuck() {
                        theme::RED
                    } else {
                        theme::AMBER
                    },
                )
            } else {
                ("█", theme::stage_color(stage))
            };
            buf[(bar_x + x, y)].set_symbol(ch).set_fg(color);
        }
    }
    if let Some(nc) = now_col {
        let buf = f.buffer_mut();
        for y in inner.y + 1..inner.bottom().saturating_sub(1) {
            buf[(bar_x + nc.min(bar_w - 1), y)]
                .set_symbol("│")
                .set_fg(theme::CORAL);
        }
    }
    if list.is_empty() {
        f.render_widget(
            Line::from(Span::styled("No runs today.", theme::muted())),
            Rect {
                y: inner.y + 1,
                height: 1,
                ..inner
            },
        );
    }

    // Legend.
    let mut legend = vec![];
    for s in [
        Stage::Queued,
        Stage::Intake,
        Stage::Plan,
        Stage::Build,
        Stage::Review,
    ] {
        legend.push(Span::styled(
            "█ ",
            Style::default().fg(theme::stage_color(s)),
        ));
        legend.push(Span::styled(
            format!("{}  ", s.label().to_lowercase()),
            theme::muted(),
        ));
    }
    legend.push(Span::styled("╱ ", Style::default().fg(theme::AMBER)));
    legend.push(Span::styled("waiting on you  ", theme::muted()));
    legend.push(Span::styled("│ ", Style::default().fg(theme::CORAL)));
    legend.push(Span::styled("now   ←/→ scroll · -/+ zoom", theme::muted()));
    f.render_widget(
        Line::from(legend),
        Rect {
            y: inner.bottom() - 1,
            height: 1,
            ..inner
        },
    );
}

// ---- 4: worker lanes ----

fn draw_lanes(f: &mut Frame, app: &App, area: Rect) {
    let slots = app.worker_slots();
    let lanes = runs::lanes(&app.state, slots);
    let k = |a| super::common::key_of(app, a);
    let block = panel(
        Line::from(vec![
            title("Worker lanes"),
            Span::styled(
                format!(
                    "slots {}/{} busy · {} fewer · {} more ",
                    app.state.busy_slots(),
                    slots,
                    k(Action::BoardLess),
                    k(Action::BoardMore)
                ),
                theme::muted(),
            ),
        ]),
        inside(app),
    );
    let inner = block.inner(area);
    f.render_widget(block, area);
    let w = inner.width as usize;
    let name_w = 16usize;
    // Activity sparkline column (dropped on narrow screens).
    let spark_w = if w >= 70 { 12usize } else { 0 };
    let now_w = (w.saturating_sub(name_w + spark_w)) * 55 / 100;
    let next_w = w.saturating_sub(name_w + spark_w + now_w);
    let header = Line::from(vec![
        Span::styled(format!("{:<name_w$}", "lane"), theme::dim()),
        Span::styled(
            format!("{:<spark_w$}", if spark_w > 0 { "activity" } else { "" }),
            theme::dim(),
        ),
        Span::styled(format!("{:<now_w$}", "now"), theme::dim()),
        Span::styled("up next", theme::dim()),
    ]);
    f.render_widget(header, Rect { height: 1, ..inner });
    let cur = app.board.cursor.min(lanes.len().saturating_sub(1));
    let h = inner.height.saturating_sub(1) as usize;
    let offset = if cur >= h { cur + 1 - h } else { 0 };
    for (i, lane) in lanes.iter().enumerate().skip(offset).take(h) {
        let row = Rect {
            y: inner.y + 1 + (i - offset) as u16,
            height: 1,
            ..inner
        };
        if i == cur {
            select_row(f, app, row);
        }
        let busy = lane.now.is_some();
        let dot = if busy {
            Span::styled(
                format!("{} ", theme::spinner(app.frame)),
                Style::default().fg(theme::BLUE),
            )
        } else {
            Span::styled("○ ", theme::dim())
        };
        let mut spark = vec![];
        if spark_w > 0 {
            match &lane.worker {
                Some((r, w)) => {
                    spark = sparkline(&app.worker_activity(r, w), spark_w - 2, theme::BLUE)
                }
                // Slots and the orchestrator/reviewer have no per-worker history.
                None => spark.push(Span::raw(" ".repeat(spark_w - 2))),
            }
            spark.push(Span::raw("  "));
        }
        let over = lane.name.contains("over");
        let name_style = if over {
            Style::default().fg(theme::CORAL)
        } else {
            theme::bold(theme::TEXT)
        };
        let now = lane
            .now
            .as_ref()
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| "idle".into());
        let next = lane
            .next
            .as_ref()
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        let mut spans = vec![
            dot,
            Span::styled(
                format!(
                    "{:<width$}",
                    truncate(&lane.name, name_w - 2),
                    width = name_w - 2
                ),
                name_style,
            ),
        ];
        spans.extend(spark);
        spans.extend([
            Span::styled(
                format!("{:<now_w$}", truncate(&now, now_w.saturating_sub(1))),
                if busy { theme::text() } else { theme::dim() },
            ),
            Span::styled(
                truncate(&next, next_w),
                theme::muted().add_modifier(Modifier::ITALIC),
            ),
        ]);
        f.render_widget(Line::from(spans), row);
    }
}
