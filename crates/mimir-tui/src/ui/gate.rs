//! The gate screen: the editable PR draft or merge commit, the checks and the changed files
//! per worker.

use super::common::{
    PIPELINE_BAR_H, base_label, draw_pipeline_bar, panel, run_header, title, truncate,
};
use crate::app::App;
use crate::factory::{Run, Target};
use crate::keymap::Action;
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

pub fn draw(f: &mut Frame, app: &App, r: &Run, area: Rect) {
    let local = r.target == Target::LocalMerge;
    let approve = match (r.in_place, local) {
        // In place the work is already on the base branch: approving commits it there.
        (true, _) => format!("approve & commit on {}", base_label(r)),
        (false, true) => format!("approve & merge into {}", base_label(r)),
        (false, false) => "approve & create PR".into(),
    };
    let mut actions = vec![(Action::GateApprove, approve.as_str())];
    if super::common::has_pending(r) {
        actions.insert(0, (Action::RunAnswer, "respond"));
    }
    if !local {
        actions.push((Action::GateDraft, "draft"));
    }
    actions.extend([
        (Action::GateSendBack, "send back"),
        (Action::GateOptions, "options"),
        (
            Action::GateEdit,
            if local { "edit message" } else { "edit PR" },
        ),
        (Action::GateNote, "note"),
        (Action::GateDiff, "diff"),
        (Action::RunPlan, "plan"),
        (Action::GateDiscard, "discard"),
    ]);
    let fu_lines = super::run::follow_up_lines(app, r, area.width.saturating_sub(2) as usize);
    let [head, bar, ban, body] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(PIPELINE_BAR_H),
        Constraint::Length(fu_lines.len() as u16),
        Constraint::Min(4),
    ])
    .areas(area);
    run_header(f, app, r, head, &actions);
    draw_pipeline_bar(f, app, r, bar);
    if !fu_lines.is_empty() {
        f.render_widget(Paragraph::new(fu_lines), ban);
    }
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(body);

    // PR draft.
    let draft = app.pr_draft(r);
    let edited = app.gate_drafts.contains_key(&r.id);
    let draft_title = match (r.in_place, local) {
        (true, _) => "Commit",
        (false, true) => "Merge commit",
        (false, false) => "Pull request",
    };
    let mut t = vec![title(draft_title)];
    if edited {
        t.push(Span::styled("edited ", Style::default().fg(theme::AMBER)));
    }
    t.push(Span::styled(
        format!("{} edit ", super::common::key_of(app, Action::GateEdit)),
        theme::dim(),
    ));
    let block = panel(Line::from(t), true);
    let inner = block.inner(left);
    f.render_widget(block, left);
    let mut lines = vec![
        Line::from(Span::styled(
            if draft.title.is_empty() {
                "(no title yet)".to_string()
            } else {
                draft.title.clone()
            },
            theme::bold(theme::TEXT),
        )),
        Line::from(Span::styled(
            "─".repeat(inner.width as usize),
            Style::default().fg(theme::BORDER),
        )),
    ];
    if draft.body.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            "(no description yet)",
            theme::muted(),
        )));
    }
    lines.extend(
        draft
            .body
            .lines()
            .map(|l| Line::from(Span::styled(l.to_string(), theme::text()))),
    );
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);

    // Checks.
    let open = crate::runs::open_findings(r);
    let open_lines = if open.is_empty() {
        0
    } else {
        open.len() as u16 + 1
    };
    let check_lines = r.checks.len() as u16
        + open_lines
        + if r.assumptions.is_empty() {
            0
        } else {
            r.assumptions.len() as u16 + 1
        };
    let checks_h = (check_lines.max(1) + 2).min(right.height / 2 + 2);
    let [checks, files] =
        Layout::vertical([Constraint::Length(checks_h), Constraint::Min(3)]).areas(right);
    let block = panel(Line::from(title("Checks")), false);
    let inner = block.inner(checks);
    f.render_widget(block, checks);
    let w = inner.width as usize;
    let mut lines: Vec<Line> = r
        .checks
        .iter()
        .map(|c| {
            let (icon, color) = theme::check_icon(c.state, app.frame);
            let label = c.kind.label();
            let detail = if c.detail.is_empty() {
                String::new()
            } else {
                format!(
                    "  {}",
                    truncate(&c.detail, w.saturating_sub(label.chars().count() + 4))
                )
            };
            Line::from(vec![
                Span::styled(format!("{icon} "), Style::default().fg(color)),
                Span::styled(label.to_string(), theme::text()),
                Span::styled(detail, theme::muted()),
            ])
        })
        .collect();
    if r.checks.is_empty() {
        lines.push(Line::from(Span::styled(
            "Checks are running…",
            theme::muted(),
        )));
    }
    if !r.assumptions.is_empty() {
        lines.push(Line::from(Span::styled(
            "Assumptions:",
            Style::default().fg(theme::AMBER),
        )));
        lines.extend(
            r.assumptions
                .iter()
                .map(|a| Line::from(Span::styled(format!("  • {a}"), theme::text()))),
        );
    }
    if !open.is_empty() {
        lines.push(Line::from(Span::styled(
            match crate::runs::active_halt(r) {
                Some(h) => format!("Open findings · {}", h.label()),
                None => "Open findings".to_string(),
            },
            Style::default().fg(theme::CORAL),
        )));
        for fd in &open {
            let loc = match (&fd.file, fd.line) {
                (Some(file), Some(l)) => format!("{file}:{l} "),
                (Some(file), None) => format!("{file} "),
                _ => String::new(),
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "  {}",
                    truncate(&format!("{loc}{}", fd.text), w.saturating_sub(2))
                ),
                theme::text(),
            )));
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);

    // Changed files per worker.
    let total: (u32, u32) = r
        .workers
        .iter()
        .fold((0, 0), |acc, w| (acc.0 + w.diff.0, acc.1 + w.diff.1));
    let block = panel(
        Line::from(vec![
            title("Changed files"),
            Span::styled(format!("+{}", total.0), Style::default().fg(theme::GREEN)),
            Span::raw(" "),
            Span::styled(format!("−{} ", total.1), Style::default().fg(theme::CORAL)),
        ]),
        false,
    );
    let inner = block.inner(files);
    f.render_widget(block, files);
    let mut lines: Vec<Line> = vec![];
    for wk in &r.workers {
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", wk.name), theme::bold(theme::BLUE)),
            Span::styled(format!("+{}", wk.diff.0), Style::default().fg(theme::GREEN)),
            Span::raw(" "),
            Span::styled(format!("−{}", wk.diff.1), Style::default().fg(theme::CORAL)),
            Span::styled(
                format!("  {} files", wk.files_touched.len()),
                theme::muted(),
            ),
        ]));
        for file in &wk.files_touched {
            lines.push(Line::from(Span::styled(
                format!("  {}", truncate(file, w.saturating_sub(2))),
                theme::text(),
            )));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "No files recorded.",
            theme::muted(),
        )));
    }
    f.render_widget(Paragraph::new(lines), inner);
}
