//! The intake screen: the orchestrator's questions with lettered options and a free-text
//! answer, what it figured out, and the original request.

use super::common::{PIPELINE_BAR_H, draw_pipeline_bar, panel, run_header, title};
use crate::app::{AnswerSel, App};
use crate::factory::{Run, Source};
use crate::keymap::Action;
use crate::runs::open_questions;
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

pub fn draw(f: &mut Frame, app: &App, r: &Run, area: Rect) {
    let actions = [
        (Action::IntakeSubmit, "submit"),
        (Action::IntakeAssume, "let it assume"),
        (Action::IntakeReject, "reject"),
        (Action::RunOrchestrator, "orchestrator"),
    ];
    let qs = open_questions(r);
    let ui = app.intake_for(&r.id);
    let cur = ui.map_or(0, |u| u.question.min(qs.len().saturating_sub(1)));
    // Build the (wrapped) question lines first: the panel is sized to fit them.
    let width = area.width.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = vec![];
    let mut cursor: Option<Position> = None;
    let mut cur_line = 0;
    let mut cur_end = 0;
    for (i, q) in qs.iter().enumerate() {
        let is_cur = i == cur;
        if is_cur {
            cur_line = lines.len();
        }
        let ans = ui.and_then(|u| u.answers.get(&q.id));
        let marker = if is_cur { "▶" } else { " " };
        let num_style = if ans.is_some() {
            Style::default().fg(theme::GREEN)
        } else {
            Style::default().fg(theme::AMBER)
        };
        let text_style = if is_cur {
            theme::bold(theme::TEXT)
        } else {
            theme::text()
        };
        let lead = vec![
            Span::styled(format!("{marker} "), Style::default().fg(theme::BLUE)),
            Span::styled(
                format!("{}. ", i + 1),
                num_style.add_modifier(Modifier::BOLD),
            ),
        ];
        lines.extend(wrap(lead, words(&q.text, text_style), width));

        let mut atoms: Vec<Vec<Span<'static>>> = vec![];
        for (k, o) in q.options.iter().enumerate() {
            let picked = matches!(ans, Some(AnswerSel::Option(p)) if *p == k);
            let style = if picked {
                theme::bold(theme::BG).bg(theme::AMBER)
            } else {
                theme::text()
            };
            let chip = Span::styled(
                format!(" {} ", (b'a' + k as u8) as char),
                if picked { style } else { theme::kbd() },
            );
            // Keep the letter on the same line as the option's first word.
            let mut ws = words(&format!(" {o} "), style);
            if ws.is_empty() {
                ws.push(vec![Span::styled("  ", style)]);
            }
            let mut first = vec![chip, Span::styled(" ", style)];
            first.extend(ws.remove(0));
            ws.insert(0, first);
            if let Some(last) = ws.last_mut() {
                last.push(Span::styled(" ", style));
                last.push(Span::raw("  "));
            }
            atoms.extend(ws);
        }
        if q.options.is_empty() {
            atoms.push(vec![Span::styled("(free text)", theme::dim())]);
        }
        lines.extend(wrap(vec![Span::raw("     ")], atoms, width));

        let editing = if is_cur {
            ui.and_then(|u| u.editing.as_ref())
        } else {
            None
        };
        match (editing, ans) {
            (Some(ed), _) => {
                let label = "     ✎ ";
                let before: String = ed.value().chars().take(ed.cursor()).collect();
                let x = label.chars().count() as u16 + Line::from(before).width() as u16;
                cursor = Some(Position::new(x, lines.len() as u16));
                lines.push(Line::from(vec![
                    Span::styled(label, Style::default().fg(theme::BLUE)),
                    Span::styled(ed.value(), theme::text().bg(theme::RAISED)),
                    Span::styled("  enter done · esc cancel", theme::dim()),
                ]));
            }
            (None, Some(AnswerSel::Text(t))) => lines.extend(wrap(
                vec![Span::styled("     ✎ ", theme::muted())],
                words(t, Style::default().fg(theme::AMBER)),
                width,
            )),
            (None, _) if is_cur => lines.push(Line::from(Span::styled(
                format!(
                    "     ✎ {} to type an answer",
                    super::common::key_of(app, Action::IntakeEdit)
                ),
                theme::dim(),
            ))),
            _ => lines.push(Line::from("")),
        }
        lines.push(Line::from(""));
        if is_cur {
            cur_end = lines.len();
        }
    }

    let q_lines = (lines.len() as u16).max(1) + 2;
    let qh = q_lines
        .min(area.height.saturating_sub(2 + PIPELINE_BAR_H + 6))
        .max(3);
    let [head, bar, questions, bottom] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(PIPELINE_BAR_H),
        Constraint::Length(qh),
        Constraint::Min(4),
    ])
    .areas(area);
    run_header(f, app, r, head, &actions);
    draw_pipeline_bar(f, app, r, bar);

    let mut t = vec![title("Questions")];
    let answered = qs
        .iter()
        .filter(|q| ui.is_some_and(|u| u.answers.contains_key(&q.id)))
        .count();
    t.push(Span::styled(
        format!("{answered}/{} answered ", qs.len()),
        theme::muted(),
    ));
    let block = panel(Line::from(t), true);
    let inner = block.inner(questions);
    f.render_widget(block, questions);
    if qs.is_empty() {
        f.render_widget(
            Line::from(Span::styled("No open questions.", theme::muted())),
            inner,
        );
    }
    // Keep the current question in view.
    let h = inner.height as usize;
    let offset = cur_end.saturating_sub(h).min(cur_line);
    f.render_widget(Paragraph::new(lines).scroll((offset as u16, 0)), inner);
    if let Some(p) = cursor
        && app.modal.is_none()
    {
        let (x, y) = (inner.x + p.x, inner.y + p.y.saturating_sub(offset as u16));
        if y < inner.bottom() && x < inner.right() {
            f.set_cursor_position(Position::new(x, y));
        }
    }

    let [known, req] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(bottom);
    let block = panel(Line::from(title("What it figured out")), false);
    let inner = block.inner(known);
    f.render_widget(block, known);
    let bullet = |s: &String| {
        Line::from(vec![
            Span::styled("• ", Style::default().fg(theme::BLUE)),
            Span::styled(s.clone(), theme::text()),
        ])
    };
    let mut items: Vec<Line> = if r.figured_out.is_empty() && r.invariants.is_empty() {
        vec![Line::from(Span::styled(
            "Nothing reported yet.",
            theme::muted(),
        ))]
    } else {
        r.figured_out.iter().map(bullet).collect()
    };
    if !r.invariants.is_empty() {
        if !r.figured_out.is_empty() {
            items.push(Line::default());
        }
        items.push(Line::from(title("Must hold")));
        items.extend(r.invariants.iter().map(bullet));
    }
    f.render_widget(Paragraph::new(items).wrap(Wrap { trim: false }), inner);

    let mut t = vec![title("Original request")];
    if let Source::Linear { key } = &r.source {
        t.push(Span::styled(
            format!("Linear {key} "),
            Style::default().fg(theme::BLUE),
        ));
    }
    let block = panel(Line::from(t), false);
    let inner = block.inner(req);
    f.render_widget(block, req);
    f.render_widget(
        Paragraph::new(r.request.clone())
            .style(theme::text())
            .wrap(Wrap { trim: false }),
        inner,
    );
}

/// Words of `text` as wrap atoms, each with a trailing space.
fn words(text: &str, style: Style) -> Vec<Vec<Span<'static>>> {
    text.split_whitespace()
        .map(|w| vec![Span::styled(format!("{w} "), style)])
        .collect()
}

/// Lay out `atoms` (never split) after `lead`, wrapping at `width`; continuation lines are
/// indented to the width of `lead`. Trailing spaces don't count towards fitting.
fn wrap(
    lead: Vec<Span<'static>>,
    atoms: Vec<Vec<Span<'static>>>,
    width: usize,
) -> Vec<Line<'static>> {
    let indent: usize = lead.iter().map(Span::width).sum();
    let mut lines = vec![];
    let mut cur = lead;
    let mut cur_w = indent;
    let mut empty = true;
    for atom in atoms {
        let w: usize = atom.iter().map(Span::width).sum();
        let trailing = atom
            .last()
            .map_or(0, |s| s.content.len() - s.content.trim_end().len());
        if !empty && cur_w + w - trailing > width {
            lines.push(Line::from(std::mem::take(&mut cur)));
            cur.push(Span::raw(" ".repeat(indent)));
            cur_w = indent;
        }
        cur_w += w;
        cur.extend(atom);
        empty = false;
    }
    lines.push(Line::from(cur));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn wraps_with_hanging_indent() {
        let lines = wrap(
            vec![Span::raw("1. ")],
            words("alpha beta gamma delta", Style::default()),
            14,
        );
        let got: Vec<String> = lines
            .iter()
            .map(|l| text(l).trim_end().to_string())
            .collect();
        assert_eq!(got, ["1. alpha beta", "   gamma delta"]);
        assert!(
            lines
                .iter()
                .all(|l| text(l).trim_end().chars().count() <= 14)
        );
    }
}
