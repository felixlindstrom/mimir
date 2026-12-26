//! Drawing helpers shared by the factory screens: key chips, run headers, stage tracks.

use crate::app::App;
use crate::factory::{Run, Stage};
use crate::keymap::Action;
use crate::model::now_secs;
use crate::runs::fmt_elapsed;
use crate::theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders};

pub(crate) use super::truncate;

/// Whether the run waits on a response: escalation, an agent question or a follow-up plan.
pub fn has_pending(r: &crate::factory::Run) -> bool {
    matches!(
        r.blocker,
        Some(crate::factory::Blocker::Escalation | crate::factory::Blocker::Findings)
    ) || !r.agent_questions.is_empty()
        || r.pending_plan.is_some()
}

/// The first key bound to `a` ("" if unbound).
pub fn key_of(app: &App, a: Action) -> String {
    app.keymap.keys_for(a).first().cloned().unwrap_or_default()
}

/// The run header's action toolbar: key chips separated by a dim `·`, the first (primary)
/// action highlighted. Chips that do not fit in `width` are dropped whole.
pub fn toolbar(app: &App, items: &[(Action, &str)], width: usize) -> Line<'static> {
    let chips: Vec<(String, &str, bool)> = items
        .iter()
        .map(|(a, l)| (key_of(app, *a), *l, *a == Action::RunAnswer))
        .filter(|(k, _, _)| !k.is_empty())
        .collect();
    let chip_w = |(k, l, _): &(String, &str, bool)| k.chars().count() + 3 + l.chars().count();
    let full = 1 + chips.iter().map(chip_w).sum::<usize>() + 3 * chips.len().saturating_sub(1);
    // Fall back to plain two-space gaps when the dotted separators would push chips off.
    let sep = if full <= width { " · " } else { "  " };
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1;
    for (i, chip) in chips.iter().enumerate() {
        let gap = if i == 0 { 0 } else { sep.chars().count() };
        if used + gap + chip_w(chip) > width {
            break;
        }
        if i > 0 {
            spans.push(Span::styled(sep, theme::dim()));
        }
        let (kstyle, lstyle) = if chip.2 {
            // A pending follow-up plan waits for the user: amber stands out from the rest.
            (
                theme::bold(theme::BG).bg(theme::AMBER),
                theme::bold(theme::AMBER),
            )
        } else if i == 0 {
            (
                theme::bold(theme::BG).bg(theme::BLUE),
                theme::bold(theme::TEXT),
            )
        } else {
            (theme::kbd(), theme::muted())
        };
        spans.push(Span::styled(format!(" {} ", chip.0), kstyle));
        spans.push(Span::styled(format!(" {}", chip.1), lstyle));
        used += gap + chip_w(chip);
    }
    Line::from(spans)
}

/// The title of an agent card: its number key, name and dim tags (model, effort).
pub fn card_title(key: Option<usize>, name: &str, tags: &[Option<&str>]) -> Line<'static> {
    let mut head = vec![];
    if let Some(k) = key {
        head.push(Span::styled(format!(" {k} "), theme::kbd()));
    }
    head.push(Span::styled(format!(" {name} "), theme::bold(theme::TEXT)));
    for tag in tags.iter().copied().flatten().filter(|t| !t.is_empty()) {
        head.push(Span::styled(format!("{tag} "), theme::dim()));
    }
    Line::from(head)
}

/// The time an agent has taken, for a card's top right corner (green once it is done).
pub fn card_time(secs: u64, done: bool) -> Line<'static> {
    let style = if done {
        Style::default().fg(theme::GREEN)
    } else {
        theme::muted()
    };
    Line::from(Span::styled(
        format!(" {} ", crate::runs::fmt_span(secs)),
        style,
    ))
    .right_aligned()
}

/// A rounded panel; blue border when focused.
pub fn panel(title: impl Into<Line<'static>>, focused: bool) -> Block<'static> {
    let border = if focused { theme::BLUE } else { theme::BORDER };
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border))
        .title(title.into())
        .style(Style::default().bg(theme::SURFACE).fg(theme::TEXT))
}

pub fn title(s: &str) -> Span<'static> {
    Span::styled(format!(" {s} "), theme::bold(theme::TEXT))
}

/// Fill an area with the app background.
pub fn fill_bg(f: &mut Frame, area: Rect) {
    f.buffer_mut()
        .set_style(area, Style::default().bg(theme::BG).fg(theme::TEXT));
}

/// Short id styled by status (amber if it needs you, blue otherwise).
pub fn short_id(r: &Run) -> Span<'static> {
    Span::styled(r.short_id(), theme::bold(theme::run_color(r)))
}

/// The branch a run merges into, for labels ("the base branch" for runs that predate it).
pub fn base_label(r: &Run) -> String {
    if r.base.trim().is_empty() {
        "the base branch".into()
    } else {
        r.base.clone()
    }
}

/// Where a finished run landed: "merged into main" or the PR's URL.
pub fn landed(r: &Run) -> Option<String> {
    match (&r.merged_into, &r.pr_url) {
        (Some(b), _) => Some(format!("merged into {b}")),
        (None, Some(url)) => Some(url.clone()),
        _ => None,
    }
}

/// Height of the pipeline bar slot under the run header: the bar with a blank row above and
/// below.
pub const PIPELINE_BAR_H: u16 = 3;

/// The pipeline bar centred vertically in `area`, inset by one column on each side.
pub fn draw_pipeline_bar(f: &mut Frame, app: &App, r: &Run, area: Rect) {
    if area.height == 0 || area.width < 2 {
        return;
    }
    let row = Rect {
        x: area.x + 1,
        y: area.y + area.height.min(PIPELINE_BAR_H) / 2,
        width: area.width - 2,
        height: 1,
    };
    f.render_widget(
        pipeline_bar_max(r, row.width, app.frame, now_secs(), app.max_rounds),
        row,
    );
}

/// Two header lines: id, title, project, stage and elapsed; then the action chips.
pub fn run_header(f: &mut Frame, app: &App, r: &Run, area: Rect, actions: &[(Action, &str)]) {
    if area.height == 0 {
        return;
    }
    let proj = app
        .state
        .project(&r.project_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "?".into());
    let now = now_secs();
    let mut right = format!("{proj} · {} · {}", r.label(), fmt_elapsed(r.elapsed(now)));
    if let Some(l) = landed(r) {
        right.push_str(&format!(" · {l}"));
    }
    if r.needs_you() {
        right.push_str(&format!(
            " · waiting {}",
            fmt_elapsed(now.saturating_sub(r.stage_since()))
        ));
    }
    let check = r.stage == Stage::Done;
    let used = r.short_id().len() + 4 + right.chars().count() + if check { 2 } else { 0 };
    let title = truncate(&r.title, (area.width as usize).saturating_sub(used));
    let pad = (area.width as usize).saturating_sub(used + title.chars().count());
    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            if check { "✓ " } else { "" },
            Style::default().fg(theme::GREEN),
        ),
        short_id(r),
        Span::raw("  "),
        Span::styled(title, theme::bold(theme::TEXT)),
        Span::raw(" ".repeat(pad)),
        Span::styled(right, Style::default().fg(theme::run_color(r))),
        Span::raw(" "),
    ]);
    f.render_widget(line, Rect { height: 1, ..area });
    if area.height > 1 {
        f.render_widget(
            toolbar(app, actions, area.width as usize),
            Rect {
                y: area.y + 1,
                height: 1,
                ..area
            },
        );
    }
}

/// `●─●─◉─○─○`: done stages (each in its stage colour), the current one, upcoming ones.
pub fn dot_track(r: &Run, frame: u64) -> Vec<Span<'static>> {
    let cur = r.stage.pipeline_index();
    let mut out = vec![];
    for (i, s) in Stage::PIPELINE.iter().enumerate() {
        if i > 0 {
            let done = cur.is_some_and(|c| c >= i);
            let color = if done {
                theme::mix(
                    theme::stage_color(Stage::PIPELINE[i - 1]),
                    theme::stage_color(*s),
                    0.5,
                )
            } else {
                theme::BORDER
            };
            out.push(Span::styled("─", Style::default().fg(color)));
        }
        let (glyph, color) = match cur {
            Some(c) if c > i => (
                "●",
                if r.stage == Stage::Failed {
                    theme::CORAL
                } else {
                    theme::stage_color(*s)
                },
            ),
            Some(c) if c == i => (
                "◉",
                if r.needs_you() {
                    theme::pulse_of(theme::alert_color(r), frame)
                } else {
                    theme::stage_color(*s)
                },
            ),
            _ => ("○", theme::DIM),
        };
        out.push(Span::styled(glyph, Style::default().fg(color)));
    }
    out
}

/// The 5-stage pipeline bar with labels, fitted to `width`. Finished stages show a ✓ in
/// their stage colour and the connectors between them glow in a gradient; the current stage
/// is bold in its stage colour and spins, or pulses amber (◆) when it needs you; upcoming stages
/// are dim. A `stage n/5` counter sits on the right when there is room. On narrow widths
/// the counter goes first, then the labels of all but the current stage, then it clips.
#[cfg(test)]
pub fn pipeline_bar(r: &Run, width: u16, frame: u64, now: u64) -> Line<'static> {
    pipeline_bar_max(r, width, frame, now, 0)
}

/// `pipeline_bar` knowing the round budget (0 = unknown), so a run saved past its budget
/// reads "budget reached" instead of a round number above it.
pub fn pipeline_bar_max(r: &Run, width: u16, frame: u64, now: u64, max: u8) -> Line<'static> {
    let w = width as usize;
    let cur = r.stage.pipeline_index();
    let n = Stage::PIPELINE.len();
    let failed = r.stage == Stage::Failed;

    // (glyph, label, glyph style, label style, accent colour if current, index) per stage.
    let mut stages = vec![];
    for (i, s) in Stage::PIPELINE.iter().enumerate() {
        let color = theme::stage_color(*s);
        let mut label = s.label().to_string();
        let (glyph, gstyle, mut lstyle, pill) = match cur {
            Some(c) if c > i => {
                let c = if failed { theme::CORAL } else { color };
                ("✓", Style::default().fg(c), theme::muted(), None)
            }
            Some(c) if c == i => {
                let (g, tint) = if r.needs_you() {
                    ("◆", theme::pulse_of(theme::alert_color(r), frame))
                } else if theme::run_active(r) {
                    (theme::spinner(frame), color)
                } else {
                    ("◉", color)
                };
                // No background block: a 1-row tint reads as a boxy smudge in a terminal.
                // The current stage stands out by its colour and weight instead.
                let base = if r.needs_you() {
                    theme::alert_color(r)
                } else {
                    color
                };
                (g, theme::bold(tint), theme::bold(base), Some(base))
            }
            _ => ("○", theme::dim(), theme::dim(), None),
        };
        if *s == Stage::Review && r.skip_review && r.stage != Stage::Review {
            label = format!("{label} skipped");
            lstyle = theme::dim();
        } else if *s == Stage::Review && crate::runs::shown_halt(r, max).is_some() {
            label = format!(
                "{label} · {}",
                crate::runs::shown_halt(r, max).unwrap().label()
            );
        } else if *s == Stage::Review && r.shown_round() > 0 {
            label = format!("{label} {}", r.shown_round());
        }
        if cur == Some(i) && r.stuck() {
            let reason = crate::runs::attention_reason(r);
            if !reason.is_empty() {
                label = format!("{label} · {reason}");
            }
        }
        let gstyle =
            if *s == Stage::Review && r.skip_review && r.stage != Stage::Review && pill.is_none() {
                theme::dim()
            } else {
                gstyle
            };
        let stay =
            (cur == Some(i)).then(|| crate::runs::fmt_span(now.saturating_sub(r.stage_since())));
        stages.push((glyph, label, gstyle, lstyle, pill, i, stay));
    }
    let current = cur.filter(|&c| c < n);
    let pill_w = |compact: bool,
                  (_, label, _, _, _, i, stay): &(
        &str,
        String,
        Style,
        Style,
        Option<ratatui::style::Color>,
        usize,
        Option<String>,
    )| {
        if compact && Some(*i) != current {
            3
        } else {
            4 + label.chars().count() + stay.as_ref().map_or(0, |t| 1 + t.chars().count())
        }
    };
    let counter = current.map(|c| format!("stage {}/{n}", c + 1));
    let counter_w = counter.as_ref().map_or(0, |c| c.chars().count() + 2);
    const MIN_GAP: usize = 3;
    let need = |compact: bool| {
        stages.iter().map(|s| pill_w(compact, s)).sum::<usize>() + (n - 1) * MIN_GAP
    };
    let (compact, show_counter) = if need(false) + counter_w <= w {
        (false, counter.is_some())
    } else if need(false) <= w {
        (false, false)
    } else {
        (true, false)
    };
    let track_w = w.saturating_sub(if show_counter { counter_w } else { 0 });
    let pills_w: usize = stages.iter().map(|s| pill_w(compact, s)).sum();
    let gaps = track_w.saturating_sub(pills_w);
    let (per, extra) = (gaps / (n - 1), gaps % (n - 1));

    let mut spans = vec![];
    for (k, st) in stages.iter().enumerate() {
        let (glyph, label, gstyle, lstyle, _, i, stay) = st;
        spans.push(Span::raw(" "));
        spans.push(Span::styled(glyph.to_string(), *gstyle));
        if !compact || Some(*i) == current {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(label.clone(), *lstyle));
            if let Some(t) = stay {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(t.clone(), theme::muted()));
            }
        }
        spans.push(Span::raw(" "));
        if k + 1 < n {
            let fill = per + usize::from(k < extra);
            let color = theme::stage_color(Stage::PIPELINE[k]);
            if cur.is_some_and(|c| c > k) {
                // A gradient from this stage's colour to the next one's.
                let next = theme::stage_color(Stage::PIPELINE[k + 1]);
                for j in 0..fill {
                    let t = if fill > 1 {
                        j as f32 / (fill - 1) as f32
                    } else {
                        0.5
                    };
                    let c = if failed {
                        theme::CORAL
                    } else {
                        theme::mix(color, next, t)
                    };
                    spans.push(Span::styled("━", Style::default().fg(c)));
                }
            } else if current == Some(k) && fill > 0 {
                // A short lead-out from the current stage, fading into the track.
                let lead = fill.min(2);
                for j in 0..lead {
                    let c = theme::mix(color, theme::BORDER, 0.4 + 0.3 * j as f32);
                    spans.push(Span::styled("─", Style::default().fg(c)));
                }
                spans.push(Span::styled(
                    "─".repeat(fill - lead),
                    Style::default().fg(theme::BORDER),
                ));
            } else {
                spans.push(Span::styled(
                    "─".repeat(fill),
                    Style::default().fg(theme::BORDER),
                ));
            }
        }
    }
    if show_counter && let (Some(c), Some(text)) = (current, counter) {
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        spans.push(Span::raw(
            " ".repeat(w.saturating_sub(used + text.chars().count())),
        ));
        let color = if r.needs_you() {
            theme::alert_color(r)
        } else {
            theme::stage_color(Stage::PIPELINE[c])
        };
        spans.push(Span::styled("stage ", theme::dim()));
        spans.push(Span::styled(format!("{}", c + 1), theme::bold(color)));
        spans.push(Span::styled(format!("/{n}"), theme::dim()));
    }
    Line::from(clip(spans, w))
}

/// Cut spans so their total width is at most `max` cells.
fn clip(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    let mut left = max;
    let mut out = vec![];
    for s in spans {
        if left == 0 {
            break;
        }
        let len = s.content.chars().count();
        if len <= left {
            left -= len;
            out.push(s);
        } else {
            let cut: String = s.content.chars().take(left).collect();
            out.push(Span::styled(cut, s.style));
            left = 0;
        }
    }
    out
}

const EIGHTHS: [&str; 8] = [" ", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];

/// A smooth text progress gauge with eighth-cell resolution: `████▌░░░  60%`.
pub fn gauge(pct: u8, width: usize, color: ratatui::style::Color) -> Vec<Span<'static>> {
    let bar_w = width.saturating_sub(5).max(1);
    let eighths = (bar_w * 8 * pct.min(100) as usize)
        .div_ceil(100)
        .min(bar_w * 8);
    let (full, part) = (eighths / 8, eighths % 8);
    let mut out = vec![Span::styled("█".repeat(full), Style::default().fg(color))];
    let mut rest = bar_w - full;
    if part > 0 {
        out.push(Span::styled(
            EIGHTHS[part],
            Style::default().fg(color).bg(theme::RAISED),
        ));
        rest -= 1;
    }
    out.push(Span::styled(
        " ".repeat(rest),
        Style::default().bg(theme::RAISED),
    ));
    out.push(Span::styled(
        format!(" {:>3}%", pct.min(100)),
        theme::muted(),
    ));
    out
}

const BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// A one-line sparkline of the last `width` samples, scaled to the largest one. Missing
/// history is padded with dim baseline cells on the left.
pub fn sparkline(
    samples: &[u16],
    width: usize,
    color: ratatui::style::Color,
) -> Vec<Span<'static>> {
    let tail = &samples[samples.len().saturating_sub(width)..];
    let max = tail.iter().copied().max().unwrap_or(0).max(1) as usize;
    let mut out = vec![Span::styled(
        "▁".repeat(width - tail.len()),
        Style::default().fg(theme::BORDER),
    )];
    for &v in tail {
        if v == 0 {
            out.push(Span::styled("▁", Style::default().fg(theme::BORDER)));
        } else {
            let i = (v as usize * 8).div_ceil(max).clamp(1, 8) - 1;
            out.push(Span::styled(BARS[i], Style::default().fg(color)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn width(spans: &[Span]) -> usize {
        spans.iter().map(|s| s.content.chars().count()).sum()
    }

    #[test]
    fn gauge_is_fixed_width_with_partial_cells() {
        for pct in [0, 1, 33, 50, 99, 100, 200] {
            assert_eq!(width(&gauge(pct, 20, theme::BLUE)), 20, "pct {pct}");
        }
        let text: String = gauge(50, 13, theme::BLUE)
            .iter()
            .map(|s| s.content.to_string())
            .collect();
        assert!(text.starts_with("████ "), "{text:?}");
        let text: String = gauge(54, 13, theme::BLUE)
            .iter()
            .map(|s| s.content.to_string())
            .collect();
        assert!(text.starts_with("████▍"), "{text:?}");
    }

    fn bar_text(r: &Run, w: u16) -> String {
        pipeline_bar(r, w, 3, 1_100)
            .spans
            .iter()
            .map(|s| s.content.to_string())
            .collect()
    }

    #[test]
    fn pipeline_bar_never_exceeds_width() {
        use crate::sidebar::tests::run;
        let mut stages: Vec<Run> = [
            Stage::Queued,
            Stage::Intake,
            Stage::Plan,
            Stage::Build,
            Stage::Review,
            Stage::Gate,
            Stage::Done,
        ]
        .into_iter()
        .map(|s| run("r1", "p1", "t", s))
        .collect();
        let mut rr = run("r2", "p1", "t", Stage::Review);
        rr.review_round = 12;
        stages.push(rr);
        let mut sk = run("r3", "p1", "t", Stage::Gate);
        sk.skip_review = true;
        stages.push(sk);
        for r in &stages {
            // Elapsed times of different lengths: `0s`, `6m12s`, `1h00m`, `100h00m`.
            for dt in [0u64, 372, 3_600, 360_000] {
                let now = 1_100 + dt;
                for w in [0u16, 1, 5, 12, 20, 30, 40, 55, 60, 80, 120, 200] {
                    let line = pipeline_bar(r, w, 7, now);
                    assert!(
                        width(&line.spans) <= w as usize,
                        "{:?} at {w}, now {now}: {}",
                        r.stage,
                        width(&line.spans)
                    );
                }
                // Wide enough terminals fill the width exactly.
                assert_eq!(
                    width(&pipeline_bar(r, 120, 7, now).spans),
                    120,
                    "{:?} now {now}",
                    r.stage
                );
            }
        }
    }

    #[test]
    fn pipeline_bar_degrades_on_narrow_widths() {
        use crate::sidebar::tests::run;
        let r = run("r1", "p1", "t", Stage::Build);
        let wide = bar_text(&r, 120);
        assert!(
            wide.contains("Intake") && wide.contains("Build") && wide.ends_with("stage 3/5"),
            "{wide:?}"
        );
        // Without room for the counter or every label, the current stage keeps its label.
        let narrow = bar_text(&r, 40);
        assert!(
            narrow.contains("Build") && !narrow.contains("Intake") && !narrow.contains("stage"),
            "{narrow:?}"
        );
        let mut sk = run("r3", "p1", "t", Stage::Gate);
        sk.skip_review = true;
        assert!(bar_text(&sk, 120).contains("Review skipped"));
    }

    #[test]
    fn pipeline_bar_marks_stuck_runs_red() {
        use crate::sidebar::tests::run;
        use mimir_core::factory::Blocker;
        let bar = |r: &Run| pipeline_bar(r, 140, 0, 1_100 + 60);
        let text =
            |r: &Run| -> String { bar(r).spans.iter().map(|s| s.content.to_string()).collect() };
        let mut rv = run("r1", "p1", "t", Stage::Review);
        rv.review_round = 3;
        rv.blocker = Some(Blocker::Escalation);
        assert!(text(&rv).contains("needs override"), "{:?}", text(&rv));
        let line = bar(&rv);
        let sp = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Review 3"))
            .unwrap();
        assert_eq!(sp.style.fg, Some(theme::RED));
        let mut g = run("r2", "p1", "t", Stage::Gate);
        g.blocker = Some(Blocker::Gate);
        assert!(!text(&g).contains("·"), "{:?}", text(&g));
        let line = bar(&g);
        let sp = line
            .spans
            .iter()
            .find(|s| s.content.starts_with("Create PR"))
            .unwrap();
        assert_eq!(sp.style.fg, Some(theme::AMBER));
        let mut b = run("r3", "p1", "t", Stage::Build);
        b.waiting_panes = vec!["p".into()];
        assert!(text(&b).contains("waiting for input"), "{:?}", text(&b));
        for w in [20u16, 40, 60, 80] {
            assert!(
                bar(&rv)
                    .spans
                    .iter()
                    .map(|s| s.content.chars().count())
                    .sum::<usize>()
                    > 0
            );
            let l = pipeline_bar(&rv, w, 0, 1_160);
            assert!(
                l.spans
                    .iter()
                    .map(|s| s.content.chars().count())
                    .sum::<usize>()
                    <= w as usize
            );
        }
    }

    #[test]
    fn pipeline_bar_shows_time_in_current_stage() {
        use crate::sidebar::tests::run;
        // `run` enters its stage at t=1100.
        let text = |r: &Run, w: u16| -> String {
            pipeline_bar(r, w, 3, 1_100 + 372)
                .spans
                .iter()
                .map(|s| s.content.to_string())
                .collect()
        };
        let b = run("r1", "p1", "t", Stage::Build);
        assert!(text(&b, 120).contains("Build 6m12s"), "{:?}", text(&b, 120));
        assert!(text(&b, 40).contains("Build 6m12s"), "{:?}", text(&b, 40));
        let mut rv = run("r2", "p1", "t", Stage::Review);
        rv.review_round = 2;
        assert!(
            text(&rv, 120).contains("Review 2 6m12s"),
            "{:?}",
            text(&rv, 120)
        );
        // Queued and finished runs show no time: the bar doesn't change with `now`.
        for s in [Stage::Queued, Stage::Done] {
            let r = run("r3", "p1", "t", s);
            let at = |now: u64| -> String {
                pipeline_bar(&r, 120, 3, now)
                    .spans
                    .iter()
                    .map(|sp| sp.content.to_string())
                    .collect()
            };
            assert_eq!(at(1_100), at(1_100 + 372), "{s:?}");
            assert_eq!(at(1_100), at(1_100 + 100_000), "{s:?}");
        }
    }

    #[test]
    fn sparkline_scales_and_pads() {
        let s = sparkline(&[0, 4, 8], 5, theme::BLUE);
        assert_eq!(width(&s), 5);
        let text: String = s.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(text, "▁▁▁▄█");
        let long: Vec<u16> = (0..40).collect();
        assert_eq!(width(&sparkline(&long, 10, theme::BLUE)), 10);
    }
}
