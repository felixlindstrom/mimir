//! The Tokens panel of a run or hub: usage per agent, plus (width allowing) the run's models,
//! stats and usage over time.

use super::common::{panel, sparkline, title, truncate};
use super::usage::{family_color, model_family, share_bar};
use crate::factory::{Run, TokenSample, token_buckets};
use crate::theme;
use mimir_core::usage::{TokenTotals, fmt_tokens};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// Most rows the panel takes, borders included.
const MAX_H: u16 = 12;
/// Inner width from which the table sits beside the models and the sparkline.
const WIDE: u16 = 100;
/// Width of the role table: name, total, in, out, cache, model.
const TABLE_W: usize = 14 + 8 + 8 + 8 + 7 + 8;
/// Fewest time buckets worth a sparkline.
const MIN_SPARK: usize = 8;

/// What the panel shows, for a run or a hub.
pub struct TokenView<'a> {
    /// Usage per agent, in display order.
    pub rows: Vec<(String, TokenTotals)>,
    pub total: TokenTotals,
    pub history: &'a [TokenSample],
    pub created_at: u64,
    /// How long it has been going, in seconds.
    pub elapsed: u64,
}

fn run_view(r: &Run, now: u64) -> TokenView<'_> {
    TokenView {
        rows: r.tokens_by_agent(),
        total: r.token_total(),
        history: &r.token_history,
        created_at: r.created_at,
        elapsed: r.elapsed(now),
    }
}

/// Height of a run's Tokens panel for a panel `width` cells wide (borders included; 0 = hidden).
pub fn tokens_height(r: &Run, width: u16) -> u16 {
    if r.tokens.is_empty() {
        return 0;
    }
    view_height(&run_view(r, 0), width)
}

/// Height of the Tokens panel for a panel `width` cells wide (borders included).
pub fn view_height(v: &TokenView, width: u16) -> u16 {
    let inner = width.saturating_sub(2);
    let table = v.rows.len() as u16 + 2;
    let models = v.total.models.len() as u16;
    let has_history = v.history.len() >= 2;
    let body = if inner >= WIDE {
        // Stats line, a row per model, then the sparkline and its axis.
        table.max(1 + models + if has_history { 2 } else { 1 })
    } else {
        table + u16::from(models > 0) + u16::from(has_history)
    };
    (body + 2).min(MAX_H)
}

/// Token usage per agent role, plus the run total, the models and usage over time.
pub fn draw_tokens(f: &mut Frame, r: &Run, area: Rect, now: u64) {
    draw_view(f, &run_view(r, now), area, now);
}

pub fn draw_view(f: &mut Frame, v: &TokenView, area: Rect, now: u64) {
    let block = panel(Line::from(title("Tokens")), false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let total = &v.total;
    if inner.width >= WIDE {
        let [left, _, right] = Layout::horizontal([
            Constraint::Length(TABLE_W as u16),
            Constraint::Length(3),
            Constraint::Min(0),
        ])
        .areas(inner);
        f.render_widget(
            Paragraph::new(role_table(v, TABLE_W, left.height as usize)),
            left,
        );
        f.render_widget(
            Paragraph::new(side_lines(
                v,
                right.width as usize,
                right.height as usize,
                now,
            )),
            right,
        );
    } else {
        let w = inner.width as usize;
        let mut extras: Vec<Line<'static>> = Vec::new();
        extras.extend(model_mix_line(total, w));
        extras.extend(spark_line(v.history, w, now));
        // Extras that do not fit are dropped; the role table keeps at least its total row.
        let keep = extras.len().min((inner.height as usize).saturating_sub(3));
        extras.truncate(keep);
        let table_h = inner.height as usize - extras.len();
        let mut lines = role_table(v, w, table_h);
        lines.extend(extras);
        f.render_widget(Paragraph::new(lines), inner);
    }
}

/// Dominant model family of `t` by output tokens.
fn dominant_family(t: &TokenTotals) -> Option<&'static str> {
    let mut fams: Vec<(&'static str, u64)> = Vec::new();
    for (id, m) in &t.models {
        let fam = model_family(id);
        match fams.iter_mut().find(|(f, _)| *f == fam) {
            Some((_, v)) => *v += m.output,
            None => fams.push((fam, m.output)),
        }
    }
    fams.into_iter()
        .filter(|(_, n)| *n > 0)
        .max_by_key(|(_, n)| *n)
        .map(|(f, _)| f)
}

/// Header, a row per role (as many as fit in `height`) and the total row, which always shows.
fn role_table(v: &TokenView, width: usize, height: usize) -> Vec<Line<'static>> {
    let with_model = width >= TABLE_W;
    let row = |name: &str, t: &TokenTotals, bold: bool| {
        let hit = t
            .cache_hit_pct()
            .map(|h| format!("{}%", h.round() as i64))
            .unwrap_or_else(|| "-".into());
        let num = |n: u64| format!("{:>8}", fmt_tokens(n));
        let (name_style, total_style) = if bold {
            (theme::bold(theme::TEXT), theme::bold(theme::TEXT))
        } else {
            (theme::text(), theme::bold(theme::TEXT))
        };
        let mut spans = vec![
            Span::styled(format!("{:<14}", truncate(name, 14)), name_style),
            Span::styled(num(t.total()), total_style),
            Span::styled(num(t.input + t.cache_read + t.cache_write), theme::muted()),
            Span::styled(num(t.output), theme::muted()),
            Span::styled(format!("{hit:>7}"), theme::muted()),
        ];
        if with_model {
            spans.push(match dominant_family(t) {
                Some(fam) => Span::styled(
                    format!("  {fam:<6}"),
                    Style::default().fg(family_color(fam)),
                ),
                None => Span::styled(format!("  {:<6}", "-"), theme::dim()),
            });
        }
        Line::from(spans)
    };
    let model_head = if with_model { "  model" } else { "" };
    let mut lines = vec![Line::from(Span::styled(
        format!(
            "{:<14}{:>8}{:>8}{:>8}{:>7}{model_head}",
            "", "total", "in", "out", "cache"
        ),
        theme::dim(),
    ))];
    let room = height.saturating_sub(2);
    for (name, t) in v.rows.iter().take(room) {
        lines.push(row(name, t, false));
    }
    lines.push(row("total", &v.total, true));
    lines
}

/// Model ids by total tokens, biggest first, with "claude-" stripped.
fn models_by_total(t: &TokenTotals) -> Vec<(&str, &mimir_core::usage::ModelTokens)> {
    let mut v: Vec<_> = t.models.iter().map(|(id, m)| (id.as_str(), m)).collect();
    v.sort_by(|a, b| b.1.total().cmp(&a.1.total()).then(a.0.cmp(b.0)));
    v
}

fn short_model(id: &str) -> &str {
    id.strip_prefix("claude-").unwrap_or(id)
}

/// Right side of the wide layout: stats, the models and usage over time (bottom).
fn side_lines(v: &TokenView, w: usize, h: usize, now: u64) -> Vec<Line<'static>> {
    let total = &v.total;
    let mut lines = vec![stats_line(v, w, now)];
    let spark = spark_block(v.history, w, now);
    // The sparkline block keeps its rows; the models take what is left, then it is dropped.
    let spark_h = if h > 1 + spark.len() { spark.len() } else { 0 };
    let model_room = h.saturating_sub(1 + spark_h);
    let sum = total.total().max(1);
    let all = models_by_total(total);
    for (id, m) in all.iter().take(model_room) {
        lines.push(model_row(id, m, m.total() as f64 / sum as f64, w));
    }
    if spark_h > 0 {
        // Pin the sparkline to the bottom of the panel.
        while lines.len() + spark_h < h {
            lines.push(Line::default());
        }
        lines.extend(spark);
    }
    lines
}

/// "turns 42 · 3.1k/turn · 850 out/min · cache 91% · 1h05m"
fn stats_line(v: &TokenView, w: usize, now: u64) -> Line<'static> {
    let total = &v.total;
    let (out_spent, span) = match (v.history.first(), v.history.last()) {
        (Some(a), Some(b)) if b.at > a.at => (b.output.saturating_sub(a.output), b.at - a.at),
        _ => (total.output, now.saturating_sub(v.created_at)),
    };
    let mut parts: Vec<(String, String)> = vec![("turns".into(), total.turns.to_string())];
    if let Some(per_turn) = total.total().checked_div(total.turns) {
        parts.push((String::new(), format!("{}/turn", fmt_tokens(per_turn))));
    }
    if span >= 60 {
        let per_min = (out_spent as u128 * 60 / span as u128) as u64;
        parts.push((String::new(), format!("{} out/min", fmt_tokens(per_min))));
    }
    if let Some(h) = total.cache_hit_pct() {
        parts.push(("cache".into(), format!("{}%", h.round() as i64)));
    }
    parts.push((String::new(), crate::runs::fmt_span(v.elapsed)));
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (i, (label, value)) in parts.into_iter().enumerate() {
        let sep = if i == 0 { 0 } else { 3 };
        let len = sep + label.chars().count() + usize::from(!label.is_empty()) + value.len();
        if used + len > w {
            break;
        }
        used += len;
        if i > 0 {
            spans.push(Span::styled(" · ", theme::dim()));
        }
        if !label.is_empty() {
            spans.push(Span::styled(format!("{label} "), theme::dim()));
        }
        spans.push(Span::styled(value, theme::bold(theme::TEXT)));
    }
    Line::from(spans)
}

/// One model: marker, short id, total, output, turns and its share of the run as a bar.
fn model_row(id: &str, m: &mimir_core::usage::ModelTokens, share: f64, w: usize) -> Line<'static> {
    let color = family_color(model_family(id));
    let name_w = 20usize.min(w.saturating_sub(2));
    let mut spans = vec![
        Span::styled("■ ", Style::default().fg(color)),
        Span::styled(
            format!("{:<name_w$}", truncate(short_model(id), name_w)),
            theme::text(),
        ),
    ];
    let mut used = 2 + name_w;
    for (text, style) in [
        (
            format!(" {:>7}", fmt_tokens(m.total())),
            theme::bold(theme::TEXT),
        ),
        (format!(" {:>7} out", fmt_tokens(m.output)), theme::muted()),
        (format!(" {:>5} turns", m.turns), theme::muted()),
    ] {
        if used + text.len() > w {
            return Line::from(spans);
        }
        used += text.len();
        spans.push(Span::styled(text, style));
    }
    let bar_w = (w.saturating_sub(used + 1)).min(14);
    if bar_w >= 4 {
        spans.push(Span::raw(" "));
        spans.extend(share_bar(share, bar_w, color));
    }
    Line::from(spans)
}

/// Seconds as a coarse "42m" / "1h05m" for axis labels.
fn short_span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// Bucketed tokens scaled into u16 (keeps non-zero buckets visible) and the span in secs.
fn usage_buckets(history: &[TokenSample], n: usize, now: u64) -> Option<(Vec<u16>, Vec<u64>, u64)> {
    if history.len() < 2 || n < MIN_SPARK {
        return None;
    }
    let start = history.first()?.at;
    let last = history.last()?.at;
    let span = now.max(last).saturating_sub(start);
    let raw = token_buckets(history, n, now);
    let max = raw.iter().copied().max().unwrap_or(0).max(1);
    let scaled = raw
        .iter()
        .map(|&v| match v {
            0 => 0,
            v => ((v as u128 * u16::MAX as u128 / max as u128) as u16).max(1),
        })
        .collect();
    Some((scaled, raw, span))
}

/// The sparkline and its axis (time span and peak rate), two lines; a hint while there is
/// no history yet (one line).
fn spark_block(history: &[TokenSample], w: usize, now: u64) -> Vec<Line<'static>> {
    let Some((scaled, raw, span)) = usage_buckets(history, w, now) else {
        return vec![Line::from(Span::styled(
            "usage over time: collecting samples…",
            theme::dim(),
        ))];
    };
    let bucket_secs = (span / w as u64).max(1);
    let peak = raw.iter().copied().max().unwrap_or(0) * 60 / bucket_secs;
    let left = format!("{} ago", short_span(span));
    let mid = format!("peak {}/min", fmt_tokens(peak));
    let right = "now";
    let free = w.saturating_sub(left.len() + right.len());
    let axis = if free > mid.len() + 2 {
        let gap = free - mid.len();
        format!(
            "{left}{}{mid}{}{right}",
            " ".repeat(gap / 2),
            " ".repeat(gap - gap / 2)
        )
    } else if free >= 1 {
        format!("{left}{}{right}", " ".repeat(free))
    } else {
        String::new()
    };
    vec![
        Line::from(sparkline(&scaled, w, theme::BLUE)),
        Line::from(Span::styled(axis, theme::dim())),
    ]
}

/// Narrow layout: "usage  ▁▂▅█▃  42m".
fn spark_line(history: &[TokenSample], w: usize, now: u64) -> Option<Line<'static>> {
    const LABEL: &str = "usage  ";
    let tail_w = 6;
    let n = w.checked_sub(LABEL.len() + tail_w + 1)?;
    let (scaled, _, span) = usage_buckets(history, n, now)?;
    let mut spans = vec![Span::styled(LABEL, theme::dim())];
    spans.extend(sparkline(&scaled, n, theme::BLUE));
    spans.push(Span::styled(format!(" {}", short_span(span)), theme::dim()));
    Some(Line::from(spans))
}

/// Narrow layout: "models  ■ opus 62%  ■ sonnet 38%" by share of the run's tokens.
fn model_mix_line(total: &TokenTotals, w: usize) -> Option<Line<'static>> {
    let mut fams: Vec<(&'static str, u64)> = Vec::new();
    for (id, m) in &total.models {
        let fam = model_family(id);
        match fams.iter_mut().find(|(f, _)| *f == fam) {
            Some((_, v)) => *v += m.total(),
            None => fams.push((fam, m.total())),
        }
    }
    fams.retain(|(_, n)| *n > 0);
    fams.sort_by_key(|a| std::cmp::Reverse(a.1));
    let sum: u64 = fams.iter().map(|(_, n)| n).sum();
    if sum == 0 {
        return None;
    }
    const LABEL: &str = "models ";
    let mut spans = vec![Span::styled(LABEL, theme::dim())];
    let mut used = LABEL.len();
    for (fam, n) in fams {
        let text = format!(
            "■ {fam} {}%",
            (n as f64 * 100.0 / sum as f64).round() as u64
        );
        if used + text.chars().count() > w {
            break;
        }
        used += text.chars().count() + 2;
        spans.push(Span::styled(text, Style::default().fg(family_color(fam))));
        spans.push(Span::raw("  "));
    }
    Some(Line::from(spans))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::AgentTokens;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    const NOW: u64 = 100_000;

    fn run() -> Run {
        let app = crate::app::tests::app_with(crate::sidebar::tests::factory_state());
        let mut r = app
            .state
            .runs
            .iter()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap()
            .clone();
        r.created_at = NOW - 3_000;
        let tt = |i, o, cr, turns, model: &str| {
            let m = mimir_core::usage::ModelTokens {
                input: i,
                output: o,
                cache_read: cr,
                turns,
                ..Default::default()
            };
            TokenTotals {
                input: i,
                output: o,
                cache_read: cr,
                turns,
                models: [(model.to_string(), m)].into(),
                ..Default::default()
            }
        };
        for (p, n, t) in [
            (
                "a",
                "orchestrator",
                tt(1_000, 2_000, 0, 4, "claude-opus-5-5"),
            ),
            (
                "b",
                "worker-1",
                tt(100, 50_000, 900, 30, "claude-sonnet-5-5"),
            ),
        ] {
            r.tokens.insert(
                p.into(),
                AgentTokens {
                    agent: n.into(),
                    totals: t,
                },
            );
        }
        r
    }

    fn draw(r: &Run, w: u16) -> String {
        let h = tokens_height(r, w);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw_tokens(f, r, f.area(), NOW)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut s = String::new();
        for y in 0..h {
            for x in 0..w {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    fn with_history(r: &mut Run) {
        for i in 0..10u64 {
            r.token_history.push(TokenSample {
                at: NOW - 3_000 + i * 300,
                total: 1_000 + i * i * 600,
                output: 500 + i * i * 500,
            });
        }
    }

    #[test]
    fn tokens_panel_shows_roles_and_total() {
        let mut r = run();
        assert_eq!(
            tokens_height(&r, 60),
            7,
            "borders + header + 2 roles + total + mix"
        );
        let s = draw(&r, 60);
        assert!(s.contains("Tokens"), "{s}");
        assert!(s.contains("orchestrator"), "{s}");
        assert!(s.contains("worker-1"), "{s}");
        assert!(s.contains("total"), "{s}");
        assert!(s.contains("54.0k"), "run total 54,050: {s}");
        assert!(s.contains("90%"), "worker-1 cache hit: {s}");
        assert!(
            s.contains("opus") && s.contains("sonnet"),
            "dominant models: {s}"
        );
        // No models recorded: just the role table.
        for t in r.tokens.values_mut() {
            t.totals.models.clear();
        }
        assert_eq!(tokens_height(&r, 60), 6);
        r.tokens.clear();
        assert_eq!(tokens_height(&r, 60), 0);
    }

    #[test]
    fn wide_panel_lists_models_stats_and_usage_over_time() {
        let mut r = run();
        with_history(&mut r);
        let s = draw(&r, 130);
        assert!(s.contains("turns 34"), "turns: {s}");
        assert!(s.contains("/turn"), "tokens per turn: {s}");
        assert!(s.contains("out/min"), "output rate: {s}");
        assert!(s.contains("cache"), "{s}");
        assert!(s.contains("opus-5-5"), "model ids lose claude-: {s}");
        assert!(!s.contains("claude-opus"), "{s}");
        assert!(s.contains("sonnet-5-5"), "{s}");
        assert!(s.contains(" 30 turns"), "per-model turns: {s}");
        assert!(s.contains('█'), "share bar: {s}");
        assert!(s.contains("50m ago"), "axis start: {s}");
        assert!(s.contains("now"), "{s}");
        assert!(s.contains("peak"), "{s}");
        assert!(s.contains('▁') && s.contains('█'), "sparkline: {s}");
        assert!(s.contains("54.0k"), "{s}");
        // Models list is bigger first.
        assert!(
            s.find("sonnet-5-5").unwrap() < s.find("opus-5-5").unwrap(),
            "{s}"
        );
        // Without history the sparkline is replaced by a hint.
        r.token_history.clear();
        assert!(draw(&r, 130).contains("collecting samples"));
    }

    #[test]
    fn narrow_panel_fits_and_keeps_the_total() {
        let mut r = run();
        with_history(&mut r);
        for w in [30u16, 45, 60, 99] {
            let s = draw(&r, w);
            assert!(s.contains("total"), "w={w}: {s}");
        }
        let s = draw(&r, 60);
        assert!(s.contains("54.0k"), "{s}");
        assert!(s.contains("models "), "model mix: {s}");
        assert!(s.contains("usage "), "sparkline: {s}");
        assert!(s.contains("50m"), "{s}");
        // A panel squeezed in height drops the extras but keeps the total row.
        let mut term = Terminal::new(TestBackend::new(60, 4)).unwrap();
        term.draw(|f| draw_tokens(f, &r, f.area(), NOW)).unwrap();
        let buf = term.backend().buffer().clone();
        let all: String = (0..4)
            .flat_map(|y| (0..60).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol().to_string())
            .collect();
        assert!(all.contains("total"), "{all}");
    }

    #[test]
    fn height_is_capped() {
        let mut r = run();
        for i in 0..20 {
            r.tokens.insert(
                format!("p{i}"),
                AgentTokens {
                    agent: format!("worker-{i}"),
                    totals: TokenTotals {
                        output: 1,
                        models: [(
                            format!("claude-m{i}"),
                            mimir_core::usage::ModelTokens {
                                output: 1,
                                ..Default::default()
                            },
                        )]
                        .into(),
                        ..Default::default()
                    },
                },
            );
        }
        assert_eq!(tokens_height(&r, 60), MAX_H);
        assert_eq!(tokens_height(&r, 130), MAX_H);
        assert!(draw(&r, 130).contains("total"));
        assert!(draw(&r, 60).contains("total"));
    }
}
