//! The usage screen: one card per agent with its plan's rate-limit windows (Claude's
//! 5-hour session and weekly limits today; other agents add cards and windows as they come),
//! each with its recent history and pace, a card of token usage across all Claude sessions on
//! this machine, then a card of token usage per model and a card of token totals per mimir
//! session.

use super::common;
use crate::app::App;
use crate::keymap::Action;
use crate::model::{AppState, Session, now_secs};
use crate::runs::fmt_elapsed;
use crate::theme;
use mimir_core::usage::{
    AgentUsage, ModelTokens, TokenStats, TokenTotals, UsageWindow, fmt_reset, fmt_tokens, pace,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// Gauge colour for a percentage used: green below 50, amber below 80, red from 80.
pub fn pct_color(p: f64) -> Color {
    if p >= 80.0 {
        theme::CORAL
    } else if p >= 50.0 {
        theme::AMBER
    } else {
        theme::GREEN
    }
}

/// Compact summary of Claude's session and weekly windows, e.g. `5h 34% · wk 61%`, and
/// the higher of the two percentages (for colouring). None until either is known.
pub fn claude_summary(state: &AppState) -> Option<(String, f64)> {
    let u = state.usage_for("claude")?;
    let parts: Vec<(&str, f64)> = [("5h", "session"), ("wk", "week")]
        .into_iter()
        .filter_map(|(short, key)| u.window(key).map(|w| (short, w.percent)))
        .collect();
    if parts.is_empty() {
        return None;
    }
    let text = parts
        .iter()
        .map(|(s, p)| format!("{s} {}%", p.round() as i64))
        .collect::<Vec<_>>()
        .join(" · ");
    let max = parts.iter().map(|(_, p)| *p).fold(0.0, f64::max);
    Some((text, max))
}

/// Detail line under a window's gauge: a sparkline of its history, the burn rate per
/// hour and the pace verdict. None without history.
fn pace_line(
    u: &AgentUsage,
    win: &UsageWindow,
    indent: usize,
    w: usize,
    now: u64,
) -> Option<Line<'static>> {
    let hist = u.history.get(&win.key).map(Vec::as_slice).unwrap_or(&[]);
    let p = pace(win, hist, now);
    if hist.len() < 2 && p.is_none() {
        return None;
    }
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    let spark_w = 24.min(w.saturating_sub(indent + 40)).max(8);
    let samples: Vec<u16> = hist
        .iter()
        .map(|s| (s.percent.clamp(0.0, 100.0) * 10.0).round() as u16)
        .collect();
    spans.extend(common::sparkline(
        &samples,
        spark_w,
        theme::mix(pct_color(win.percent), theme::DIM, 0.35),
    ));
    if let Some(p) = p {
        let rate = if p.per_hour.abs() < 10.0 {
            format!("{:+.1}%/h", p.per_hour)
        } else {
            format!("{:+.0}%/h", p.per_hour)
        };
        spans.push(Span::styled(format!("  {rate}"), theme::dim()));
        spans.push(Span::styled(" · ", theme::dim()));
        match (p.hits_limit_at, p.projected_at_reset) {
            (Some(t), _) => spans.push(Span::styled(
                format!("limit {}, before reset", fmt_reset(t, now)),
                Style::default().fg(theme::CORAL),
            )),
            (None, Some(proj)) => {
                let proj = proj.clamp(0.0, 100.0);
                spans.push(Span::styled(
                    format!("~{}% at reset", proj.round() as i64),
                    Style::default().fg(pct_color(proj)),
                ));
            }
            (None, None) => {}
        }
    }
    Some(Line::from(spans))
}

/// Gauge-column offset of a card's window lines (label width plus its gap).
fn label_width(u: &AgentUsage, w: usize) -> usize {
    u.windows
        .iter()
        .map(|x| x.label.chars().count())
        .max()
        .unwrap_or(0)
        .min(w / 3)
        .max(4)
}

/// Lines of an agent's card body: one row per window (each with an optional pace line),
/// a spacer and the footer.
fn card_lines(u: &AgentUsage, w: usize, now: u64) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = vec![];
    if u.windows.is_empty() {
        let msg = if u.error.is_some() {
            "No usage data."
        } else {
            "No usage yet: fetching…"
        };
        lines.push(Line::from(Span::styled(msg, theme::muted())));
    } else {
        let label_w = label_width(u, w);
        for win in &u.windows {
            lines.push(window_line(win, label_w, w, now));
            if let Some(l) = pace_line(u, win, label_w + 2, w, now) {
                lines.push(l);
            }
        }
    }
    lines.push(Line::from(""));
    let mut foot = vec![Span::styled(
        if u.fetched_at == 0 {
            "not fetched yet".to_string()
        } else {
            format!(
                "updated {} ago",
                fmt_elapsed(now.saturating_sub(u.fetched_at))
            )
        },
        theme::dim(),
    )];
    if let Some(e) = &u.error {
        let room = w.saturating_sub(foot[0].content.chars().count() + 3);
        foot.push(Span::styled(" · ", theme::dim()));
        foot.push(Span::styled(
            common::truncate(e, room),
            Style::default().fg(theme::CORAL),
        ));
    }
    lines.push(Line::from(foot));
    lines
}

/// Inner text width of a card drawn in an area `outer` wide (borders plus a 1-cell margin).
fn inner_width(outer: u16) -> usize {
    outer.saturating_sub(4) as usize
}

pub fn draw(f: &mut Frame, app: &App, area: Rect) {
    let area = area.inner(ratatui::layout::Margin::new(1, 0));
    let [head, hints, body] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(2),
        Constraint::Min(0),
    ])
    .areas(area);
    f.render_widget(
        Line::from(vec![
            Span::raw(" "),
            Span::styled("◔ Usage", theme::bold(theme::TEXT)),
            Span::styled("  plan limits and tokens per session", theme::muted()),
        ]),
        Rect {
            y: head.y + 1,
            height: 1,
            ..head
        },
    );
    f.render_widget(
        common::toolbar(
            app,
            &[(Action::RefreshUsage, "refresh")],
            hints.width as usize,
        ),
        hints,
    );

    let now = now_secs();
    let bottom = body.y + body.height;
    let mut y = body.y;
    let usage = &app.state.usage;
    if usage.is_empty() {
        f.render_widget(
            Line::from(Span::styled("  No usage yet: fetching…", theme::muted())),
            Rect { height: 1, ..body },
        );
        y += 2;
    }
    let w = inner_width(body.width);
    for u in usage {
        if y >= bottom {
            return;
        }
        let lines = card_lines(u, w, now);
        let h = (lines.len() as u16 + 2).min(bottom - y);
        draw_card(
            f,
            u,
            lines,
            Rect {
                y,
                height: h,
                ..body
            },
        );
        y += h + 1;
    }
    if let Some(stats) = &app.state.token_stats {
        let lines = stats_lines(stats, w);
        // Like the Models card, this one yields to the Sessions card's minimum height.
        let avail = (bottom.saturating_sub(y + 1)).saturating_sub(SESSIONS_MIN);
        let h = lines.len() as u16 + 2;
        if !lines.is_empty() && h <= avail {
            draw_stats_card(
                f,
                lines,
                Rect {
                    y,
                    height: h,
                    ..body
                },
            );
            y += h + 1;
        }
    }
    // The Models card yields space to the Sessions card, which keeps at least SESSIONS_MIN rows.
    let models = aggregate_models(app);
    if !models.is_empty() {
        let avail = (bottom.saturating_sub(y + 1)).saturating_sub(SESSIONS_MIN);
        let want = models.len() as u16 + 3;
        let h = want.min(avail);
        if h >= 4 {
            draw_models(
                f,
                &models,
                Rect {
                    y,
                    height: h,
                    ..body
                },
            );
            y += h + 1;
        }
    }
    if y + 3 <= bottom {
        draw_sessions(
            f,
            app,
            Rect {
                y,
                height: bottom - y,
                ..body
            },
            now,
        );
    }
}

fn draw_card(f: &mut Frame, u: &AgentUsage, lines: Vec<Line<'static>>, area: Rect) {
    let mut title = vec![Span::styled(
        format!(" {} ", u.agent),
        theme::bold(theme::TEXT),
    )];
    if let Some(plan) = &u.plan {
        title.push(Span::styled(format!("{plan} "), theme::muted()));
    }
    let block = common::panel(Line::from(title), false);
    let inner = block.inner(area).inner(ratatui::layout::Margin::new(1, 0));
    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines), inner);
}

/// The "All Claude sessions" card: one summary line per window, then the model mix and the
/// biggest projects of the shortest window.
fn stats_lines(s: &TokenStats, w: usize) -> Vec<Line<'static>> {
    let mut lines = vec![];
    let opt = |v: Option<u64>| v.map(fmt_tokens).unwrap_or_else(|| "–".into());
    for win in &s.windows {
        let t = &win.totals;
        let mut spans = vec![
            Span::styled(lpad(&format!("{}d", win.days), 8), theme::dim()),
            Span::styled(fmt_tokens(t.total()), theme::bold(theme::TEXT)),
            Span::styled(
                format!(
                    " tokens · {} turns · {} sessions · ",
                    fmt_count(t.turns),
                    fmt_count(win.sessions)
                ),
                theme::muted(),
            ),
            Span::styled(opt(win.context_per_turn()), theme::text()),
            Span::styled(" ctx/turn · ", theme::muted()),
            Span::styled(opt(win.first_turn_avg()), theme::text()),
            Span::styled(" first turn", theme::muted()),
        ];
        if let Some(h) = t.cache_hit_pct() {
            spans.push(Span::styled(" · cache ", theme::muted()));
            spans.push(Span::styled(
                format!("{}%", h.round() as i64),
                Style::default().fg(cache_color(h)),
            ));
        }
        lines.push(Line::from(spans));
    }
    let Some(first) = s.windows.first() else {
        return lines;
    };
    if let Some(mix) = model_mix(&first.totals, w) {
        lines.push(mix);
    }
    if !first.projects.is_empty() {
        let mut spans = vec![Span::styled(lpad("top", 8), theme::dim())];
        let mut used = 8;
        for (i, p) in first.projects.iter().enumerate() {
            let item = format!("{} {}", p.name, fmt_tokens(p.tokens.total()));
            let sep = if i == 0 { 0 } else { 3 };
            if used + sep + item.chars().count() > w {
                break;
            }
            if i > 0 {
                spans.push(Span::styled(" · ", theme::dim()));
            }
            spans.push(Span::styled(item, theme::text()));
            used += sep + p.name.chars().count() + 1 + fmt_tokens(p.tokens.total()).len();
        }
        lines.push(Line::from(spans));
    }
    lines
}

fn draw_stats_card(f: &mut Frame, lines: Vec<Line<'static>>, area: Rect) {
    let block = common::panel(
        Line::from(vec![
            Span::styled(" All Claude sessions ", theme::bold(theme::TEXT)),
            Span::styled(
                "every session on this machine, not just mimir ",
                theme::muted(),
            ),
        ]),
        false,
    );
    let inner = block.inner(area).inner(ratatui::layout::Margin::new(1, 0));
    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines), inner);
}

/// `label   ██████▌░░░░  34%   resets in 2h 14m`
fn window_line(win: &UsageWindow, label_w: usize, w: usize, now: u64) -> Line<'static> {
    let pct = win.percent.clamp(0.0, 100.0);
    let reset = win
        .resets_at
        .map(|t| format!("resets {}", fmt_reset(t, now)))
        .unwrap_or_default();
    let reset_w = 18;
    let gauge_w = w.saturating_sub(label_w + 2 + reset_w + 2).max(10);
    let label = common::truncate(&win.label, label_w);
    let pad = label_w.saturating_sub(label.chars().count());
    let mut spans = vec![
        Span::styled(label, theme::text()),
        Span::raw(" ".repeat(pad + 2)),
    ];
    spans.extend(common::gauge(pct.round() as u8, gauge_w, pct_color(pct)));
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        common::truncate(&reset, reset_w),
        theme::muted(),
    ));
    Line::from(spans)
}

// Sessions card: token totals per mimir session, summed from the agents' transcripts.

/// `1,204`
fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Short model family of a model id: "opus", "sonnet", "haiku" or "other".
pub(crate) fn model_family(id: &str) -> &'static str {
    let id = id.to_ascii_lowercase();
    ["opus", "sonnet", "haiku"]
        .into_iter()
        .find(|f| id.contains(f))
        .unwrap_or("other")
}

pub(crate) fn family_color(fam: &str) -> Color {
    match fam {
        "opus" => theme::PURPLE,
        "sonnet" => theme::BLUE,
        "haiku" => theme::CYAN,
        _ => theme::MUTED,
    }
}

/// Prompt tokens of all kinds (fresh, cache reads and cache writes).
fn tokens_in(t: &TokenTotals) -> u64 {
    t.input + t.cache_read + t.cache_write
}

/// A left-aligned bar `width` cells wide filled to `frac` with eighth-cell resolution.
pub(crate) fn share_bar(frac: f64, width: usize, color: Color) -> Vec<Span<'static>> {
    const EIGHTHS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let eighths = ((frac.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize)
        .max(1)
        .min(width * 8);
    let (full, part) = (eighths / 8, eighths % 8);
    let mut s = "█".repeat(full);
    s.push_str(EIGHTHS[part]);
    let used = full + usize::from(part > 0);
    vec![
        Span::styled(s, Style::default().fg(color)),
        Span::raw(" ".repeat(width.saturating_sub(used))),
    ]
}

/// Stacked bar of output tokens per model family plus a legend with percentages.
fn model_mix(totals: &TokenTotals, w: usize) -> Option<Line<'static>> {
    let mut fams: Vec<(&'static str, u64)> = vec![];
    for (id, m) in &totals.models {
        let fam = model_family(id);
        match fams.iter_mut().find(|(f, _)| *f == fam) {
            Some((_, v)) => *v += m.output,
            None => fams.push((fam, m.output)),
        }
    }
    fams.retain(|(_, n)| *n > 0);
    fams.sort_by_key(|a| std::cmp::Reverse(a.1));
    let sum: u64 = fams.iter().map(|(_, n)| n).sum();
    if sum == 0 {
        return None;
    }
    let legend: Vec<(String, Color)> = fams
        .iter()
        .map(|(f, n)| {
            (
                format!("■ {f} {}%", (*n as f64 * 100.0 / sum as f64).round() as u64),
                family_color(f),
            )
        })
        .collect();
    let legend_w: usize = legend.iter().map(|(s, _)| s.chars().count() + 2).sum();
    let label = "models  ";
    let bar_w = w.saturating_sub(label.len() + legend_w + 2).clamp(8, 40);
    let mut spans = vec![Span::styled(label, theme::dim())];
    // Largest-remainder split of the bar so the segments add up to its width.
    let mut cells: Vec<usize> = fams
        .iter()
        .map(|(_, n)| (*n as usize * bar_w) / sum as usize)
        .collect();
    let mut rest = bar_w - cells.iter().sum::<usize>();
    let mut order: Vec<usize> = (0..fams.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse((fams[i].1 as usize * bar_w) % sum as usize));
    for i in order {
        if rest == 0 {
            break;
        }
        cells[i] += 1;
        rest -= 1;
    }
    for ((f, _), c) in fams.iter().zip(&cells) {
        spans.push(Span::styled(
            "█".repeat(*c),
            Style::default().fg(family_color(f)),
        ));
    }
    spans.push(Span::raw("  "));
    for (s, c) in legend {
        spans.push(Span::styled(s, Style::default().fg(c)));
        spans.push(Span::raw("  "));
    }
    Some(Line::from(spans))
}

/// Column layout of the sessions table for an inner width.
struct Cols {
    title: usize,
    project: usize,
    inout: bool,
    ctx: bool,
    share: usize,
}

impl Cols {
    const NUM: usize = 8;
    fn new(w: usize) -> Self {
        // icon + title + tokens + cache are always shown; the rest drop as width shrinks.
        let mut c = Cols {
            title: 0,
            project: 14,
            inout: true,
            ctx: true,
            share: 14,
        };
        let fixed = |c: &Cols| {
            2 + Self::NUM
                + 7
                + c.project
                + if c.inout { 2 * Self::NUM } else { 0 }
                + if c.ctx { Self::NUM } else { 0 }
                + if c.share > 0 { c.share + 2 } else { 0 }
        };
        let min_title = 16;
        if w < fixed(&c) + min_title {
            c.share = 0;
        }
        if w < fixed(&c) + min_title {
            c.ctx = false;
        }
        if w < fixed(&c) + min_title {
            c.project = 0;
        }
        if w < fixed(&c) + min_title {
            c.inout = false;
        }
        c.title = w.saturating_sub(fixed(&c)).max(6);
        c
    }
}

fn rpad(s: &str, w: usize) -> String {
    format!("{:>w$}", common::truncate(s, w), w = w)
}

fn lpad(s: &str, w: usize) -> String {
    format!("{:<w$}", common::truncate(s, w), w = w)
}

fn header_row(c: &Cols) -> Line<'static> {
    let mut s = format!("  {}", lpad("session", c.title));
    if c.project > 0 {
        s.push_str(&lpad(" project", c.project));
    }
    s.push_str(&rpad("tokens", Cols::NUM));
    if c.inout {
        s.push_str(&rpad("in", Cols::NUM));
        s.push_str(&rpad("out", Cols::NUM));
    }
    s.push_str(&rpad("cache", 7));
    if c.ctx {
        s.push_str(&rpad("ctx", Cols::NUM));
    }
    if c.share > 0 {
        s.push_str("  share");
    }
    Line::from(Span::styled(s, theme::dim()))
}

fn session_row(app: &App, s: &Session, t: &TokenTotals, max: u64, c: &Cols) -> Line<'static> {
    let st = &app.state;
    let archived = s.archived;
    let dimmed = |style: Style| if archived { theme::dim() } else { style };
    let (dot, dot_style) = theme::status_dot(s.status(), app.frame);
    let mut spans = vec![Span::styled(dot, dimmed(dot_style)), Span::raw(" ")];
    let run = s.run_id.as_deref().and_then(|id| st.run(id));
    let mut title_w = c.title;
    if run.is_some() {
        spans.push(Span::styled(
            "⚙ ",
            dimmed(Style::default().fg(theme::PURPLE)),
        ));
        title_w = title_w.saturating_sub(2);
    }
    // Factory-run sessions are named after their run ("⚙ Add rate limiting").
    let title = run
        .map(|r| r.title.clone())
        .unwrap_or_else(|| s.title.clone());
    spans.push(Span::styled(lpad(&title, title_w), dimmed(theme::text())));
    if c.project > 0 {
        let name = st
            .project(&s.project_id)
            .map(|p| p.name.as_str())
            .unwrap_or("");
        spans.push(Span::styled(
            format!(" {}", lpad(name, c.project - 1)),
            dimmed(theme::muted()),
        ));
    }
    spans.push(Span::styled(
        rpad(&fmt_tokens(t.total()), Cols::NUM),
        dimmed(theme::bold(theme::TEXT)),
    ));
    if c.inout {
        spans.push(Span::styled(
            rpad(&fmt_tokens(tokens_in(t)), Cols::NUM),
            dimmed(theme::muted()),
        ));
        spans.push(Span::styled(
            rpad(&fmt_tokens(t.output), Cols::NUM),
            dimmed(theme::muted()),
        ));
    }
    let (hit, color) = match t.cache_hit_pct() {
        Some(h) => (format!("{}%", h.round() as i64), cache_color(h)),
        None => ("–".into(), theme::DIM),
    };
    spans.push(Span::styled(
        rpad(&hit, 7),
        dimmed(Style::default().fg(color)),
    ));
    if c.ctx {
        let ctx = s
            .context_tokens()
            .map(fmt_tokens)
            .unwrap_or_else(|| "–".into());
        spans.push(Span::styled(rpad(&ctx, Cols::NUM), dimmed(theme::muted())));
    }
    if c.share > 0 {
        spans.push(Span::raw("  "));
        let frac = if max == 0 {
            0.0
        } else {
            t.total() as f64 / max as f64
        };
        spans.extend(share_bar(
            frac,
            c.share,
            if archived { theme::DIM } else { theme::BLUE },
        ));
    }
    Line::from(spans)
}

/// Cache hit rate colour: higher is better.
fn cache_color(p: f64) -> Color {
    if p >= 80.0 {
        theme::GREEN
    } else if p >= 50.0 {
        theme::AMBER
    } else {
        theme::CORAL
    }
}

/// `▲ biggest Fix auth 4.2M   ✎ most output Docs 312k   ◎ best cache Lint 97%`
fn highlights(rows: &[(&Session, TokenTotals)], w: usize) -> Option<Line<'static>> {
    if rows.len() < 2 || w < 60 {
        return None;
    }
    let name_w = (w.saturating_sub(60) / 3).clamp(8, 24);
    let big = &rows[0];
    let out = rows.iter().max_by_key(|(_, t)| t.output)?;
    let (cache, hit) = rows
        .iter()
        .filter_map(|r| r.1.cache_hit_pct().map(|h| (r, h)))
        .max_by(|a, b| a.1.total_cmp(&b.1))?;
    let item = |icon: &'static str, label: &'static str, s: &Session, v: String, color: Color| {
        vec![
            Span::styled(format!("{icon} "), Style::default().fg(color)),
            Span::styled(format!("{label} "), theme::dim()),
            Span::styled(common::truncate(&s.title, name_w), theme::text()),
            Span::styled(format!(" {v}"), Style::default().fg(color)),
            Span::raw("    "),
        ]
    };
    let mut spans = item(
        "▲",
        "biggest",
        big.0,
        fmt_tokens(big.1.total()),
        theme::BLUE,
    );
    spans.extend(item(
        "✎",
        "most output",
        out.0,
        fmt_tokens(out.1.output),
        theme::PURPLE,
    ));
    spans.extend(item(
        "◎",
        "best cache",
        cache.0,
        format!("{}%", hit.round() as i64),
        cache_color(hit),
    ));
    Some(Line::from(spans))
}

// Models card: token usage per model id, summed over all sessions.

/// Rows kept free for the Sessions card below the Models card.
const SESSIONS_MIN: u16 = 8;

/// Per-model tokens summed over every session (archived included), biggest first.
fn aggregate_models(app: &App) -> Vec<(String, ModelTokens)> {
    let mut map: std::collections::BTreeMap<String, ModelTokens> = Default::default();
    for s in &app.state.sessions {
        for (id, m) in s.token_totals().models {
            let e = map.entry(id).or_default();
            e.input += m.input;
            e.output += m.output;
            e.cache_read += m.cache_read;
            e.cache_write += m.cache_write;
            e.turns += m.turns;
        }
    }
    let mut rows: Vec<_> = map.into_iter().filter(|(_, m)| m.total() > 0).collect();
    rows.sort_by(|a, b| b.1.total().cmp(&a.1.total()).then_with(|| a.0.cmp(&b.0)));
    rows
}

/// Column layout of the models table for an inner width.
struct ModelCols {
    name: usize,
    inout: bool,
    turns: bool,
    share: usize,
}

impl ModelCols {
    fn new(w: usize) -> Self {
        // marker + name + tokens + cache are always shown; the rest drop as width shrinks.
        let mut c = ModelCols {
            name: 0,
            inout: true,
            turns: true,
            share: 14,
        };
        let fixed = |c: &ModelCols| {
            2 + Cols::NUM
                + 7
                + if c.inout { 2 * Cols::NUM } else { 0 }
                + if c.turns { Cols::NUM } else { 0 }
                + if c.share > 0 { c.share + 2 } else { 0 }
        };
        let min_name = 16;
        if w < fixed(&c) + min_name {
            c.share = 0;
        }
        if w < fixed(&c) + min_name {
            c.inout = false;
        }
        if w < fixed(&c) + min_name {
            c.turns = false;
        }
        c.name = w.saturating_sub(fixed(&c)).max(6);
        c
    }
}

fn draw_models(f: &mut Frame, models: &[(String, ModelTokens)], area: Rect) {
    let w = inner_width(area.width);
    let c = ModelCols::new(w);
    let mut header = format!("  {}{}", lpad("model", c.name), rpad("tokens", Cols::NUM));
    if c.inout {
        header.push_str(&rpad("in", Cols::NUM));
        header.push_str(&rpad("out", Cols::NUM));
    }
    header.push_str(&rpad("cache", 7));
    if c.turns {
        header.push_str(&rpad("turns", Cols::NUM));
    }
    if c.share > 0 {
        header.push_str("  share");
    }
    let mut lines = vec![Line::from(Span::styled(header, theme::dim()))];
    let max = models.first().map(|(_, m)| m.total()).unwrap_or(0);
    let room = (area.height as usize).saturating_sub(3);
    let shown = if models.len() <= room {
        models.len()
    } else {
        room.saturating_sub(1)
    };
    for (id, m) in &models[..shown] {
        let color = family_color(model_family(id));
        let name = id.strip_prefix("claude-").unwrap_or(id);
        let mut spans = vec![
            Span::styled("■ ", Style::default().fg(color)),
            Span::styled(lpad(name, c.name), theme::text()),
            Span::styled(
                rpad(&fmt_tokens(m.total()), Cols::NUM),
                theme::bold(theme::TEXT),
            ),
        ];
        if c.inout {
            spans.push(Span::styled(
                rpad(
                    &fmt_tokens(m.input + m.cache_read + m.cache_write),
                    Cols::NUM,
                ),
                theme::muted(),
            ));
            spans.push(Span::styled(
                rpad(&fmt_tokens(m.output), Cols::NUM),
                theme::muted(),
            ));
        }
        let (hit, hc) = match m.cache_hit_pct() {
            Some(h) => (format!("{}%", h.round() as i64), cache_color(h)),
            None => ("–".into(), theme::DIM),
        };
        spans.push(Span::styled(rpad(&hit, 7), Style::default().fg(hc)));
        if c.turns {
            spans.push(Span::styled(
                rpad(&fmt_count(m.turns), Cols::NUM),
                theme::muted(),
            ));
        }
        if c.share > 0 {
            spans.push(Span::raw("  "));
            let frac = if max == 0 {
                0.0
            } else {
                m.total() as f64 / max as f64
            };
            spans.extend(share_bar(frac, c.share, color));
        }
        lines.push(Line::from(spans));
    }
    if shown < models.len() {
        lines.push(Line::from(Span::styled(
            format!("  +{} more", models.len() - shown),
            theme::dim(),
        )));
    }
    let block = common::panel(
        Line::from(vec![
            Span::styled(" Models ", theme::bold(theme::TEXT)),
            Span::styled("tokens per model ", theme::muted()),
        ]),
        false,
    );
    let inner = block.inner(area).inner(ratatui::layout::Margin::new(1, 0));
    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_sessions(f: &mut Frame, app: &App, area: Rect, _now: u64) {
    let mut rows: Vec<(&Session, TokenTotals)> = app
        .state
        .sessions
        .iter()
        .map(|s| (s, s.token_totals()))
        .filter(|(_, t)| t.total() > 0)
        .collect();
    rows.sort_by(|a, b| {
        b.1.total()
            .cmp(&a.1.total())
            .then_with(|| a.0.title.cmp(&b.0.title))
    });
    let w = inner_width(area.width);

    let mut lines: Vec<Line> = vec![];
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "No session token data yet (collected from Claude transcripts as agents work).",
            theme::muted(),
        )));
    } else {
        let mut totals = TokenTotals::default();
        for (_, t) in &rows {
            totals.add(t);
        }
        let hit = totals.cache_hit_pct().unwrap_or(0.0);
        let pages = (totals.output as f64 * 0.75 / 500.0).round() as u64;
        let sep = || Span::styled(" · ", theme::dim());
        lines.push(Line::from(vec![
            Span::styled(
                format!(
                    "{} session{}",
                    rows.len(),
                    if rows.len() == 1 { "" } else { "s" }
                ),
                theme::text(),
            ),
            sep(),
            Span::styled(fmt_tokens(totals.total()), theme::bold(theme::TEXT)),
            Span::styled(" tokens", theme::text()),
            sep(),
            Span::styled(
                format!("{}%", hit.round() as i64),
                Style::default().fg(cache_color(hit)),
            ),
            Span::styled(" cache hits", theme::text()),
            sep(),
            Span::styled(format!("{} turns", fmt_count(totals.turns)), theme::text()),
            sep(),
            Span::styled(
                format!("≈ {} pages written", fmt_count(pages)),
                theme::muted(),
            ),
        ]));
        if let Some(l) = model_mix(&totals, w) {
            lines.push(l);
        }
        if let Some(l) = highlights(&rows, w) {
            lines.push(l);
        }
        lines.push(Line::from(""));
        let cols = Cols::new(w);
        lines.push(header_row(&cols));
        let max = rows[0].1.total();
        // Rows that fit inside the card (borders take two lines).
        let room = (area.height as usize).saturating_sub(2 + lines.len());
        let shown = if rows.len() <= room {
            rows.len()
        } else {
            room.saturating_sub(1)
        };
        for (s, t) in &rows[..shown] {
            lines.push(session_row(app, s, t, max, &cols));
        }
        if shown < rows.len() {
            lines.push(Line::from(Span::styled(
                format!("  +{} more", rows.len() - shown),
                theme::dim(),
            )));
        }
    }
    let h = (lines.len() as u16 + 2).min(area.height);
    let block = common::panel(
        Line::from(vec![
            Span::styled(" Sessions ", theme::bold(theme::TEXT)),
            Span::styled("tokens per mimir session ", theme::muted()),
        ]),
        false,
    );
    let rect = Rect { height: h, ..area };
    let inner = block.inner(rect).inner(ratatui::layout::Margin::new(1, 0));
    f.render_widget(block, rect);
    f.render_widget(Paragraph::new(lines), inner);
}
