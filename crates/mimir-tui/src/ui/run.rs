//! The run screen: header with actions, 5-stage pipeline bar, worker cards, reviewer panel
//! (round x/max and findings) and the activity log.

use super::common::{
    PIPELINE_BAR_H, base_label, card_time, card_title, draw_pipeline_bar, gauge, panel, run_header,
    sparkline, title, truncate,
};
use super::run_tokens::{draw_tokens, tokens_height};
use crate::app::App;
use crate::factory::{
    AskKind, Blocker, LogEntry, ReviewHalt, Run, RunReviewer, Source, Stage, Target, TaskStatus,
    Worker, WorkerStatus,
};
use crate::keymap::Action;
use crate::model::now_secs;
use crate::runs::{clock, fmt_span, shown_findings};
use crate::theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

pub fn draw(f: &mut Frame, app: &App, r: &Run, area: Rect) {
    let ui = app.run_ui_for(&r.id);
    let pause = if r.paused { "resume" } else { "pause" };
    let mut actions = vec![
        (Action::RunAttach, "attach"),
        (Action::RunMessage, "message"),
        (Action::RunDiff, "diff"),
        (Action::RunOpenWorktree, "worktree"),
        (Action::RunReviewer, "reviewer"),
        (Action::RunFullReview, "full review"),
        (Action::RunPause, pause),
        (Action::RunOptions, "options"),
        (Action::RunAbort, "abort"),
        (Action::RunPlan, "plan"),
    ];
    if r.stage.is_finished() {
        if r.archived {
            actions.retain(|(a, _)| *a != Action::RunAbort);
        } else if let Some(e) = actions.iter_mut().find(|(a, _)| *a == Action::RunAbort) {
            e.1 = "archive";
        }
    }
    if super::common::has_pending(r) {
        actions.insert(0, (Action::RunAnswer, "respond"));
    }
    let banner = banner(app, r);
    let fu_lines = follow_up_lines(app, r, area.width.saturating_sub(2) as usize);
    let fu_h = fu_lines.len() as u16;
    let q_lines = question_lines(app, r, ui.worker, area.width.saturating_sub(2) as usize);
    let q_h = q_lines.len() as u16;
    let worker_h = match (r.workers.is_empty(), r.unattributed.0 > 0) {
        (true, _) => 3,
        (false, other) => CARD_LINES + 2 + u16::from(other),
    };
    let rev_lines = reviewer_lines(app, r, area.width.saturating_sub(2) as usize, now_secs());
    let findings_h = if shown_findings(r).is_empty() {
        2 + u16::from(!(!rev_lines.is_empty() && r.stage == Stage::Review))
    } else {
        (r.findings.len() as u16 + 2).min(10)
    } + rev_lines.len() as u16;
    let wide = area.width >= SETUP_MIN_WIDTH;
    let review_h = if wide {
        findings_h.max(SETUP_H)
    } else {
        findings_h
    };
    let setup_h = if wide { 0 } else { SETUP_H };
    let tokens_h = tokens_height(r, area.width);
    let [
        head,
        bar,
        ban,
        fu,
        qpanel,
        workers,
        review,
        setup,
        tokens,
        log,
    ] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(PIPELINE_BAR_H),
        Constraint::Length(if banner.is_some() { 1 } else { 0 }),
        Constraint::Length(fu_h),
        Constraint::Length(q_h),
        Constraint::Length(worker_h),
        Constraint::Length(review_h),
        Constraint::Length(setup_h),
        Constraint::Length(tokens_h),
        Constraint::Min(3),
    ])
    .areas(area);
    run_header(f, app, r, head, &actions);
    draw_pipeline_bar(f, app, r, bar);
    if let Some(b) = banner {
        f.render_widget(b, ban);
    }
    if fu_h > 0 {
        f.render_widget(Paragraph::new(fu_lines), fu);
    }
    if q_h > 0 {
        f.render_widget(Paragraph::new(q_lines), qpanel);
    }
    draw_workers(f, app, r, ui.worker, workers);
    if wide {
        let [rev, set] =
            Layout::horizontal([Constraint::Min(40), Constraint::Length(46)]).areas(review);
        draw_review(f, app, r, ui.finding, rev);
        draw_setup(f, app, r, set);
    } else {
        draw_review(f, app, r, ui.finding, review);
        if setup_h > 0 {
            draw_setup(f, app, r, setup);
        }
    }
    if tokens_h > 0 {
        draw_tokens(f, r, tokens, now_secs());
    }
    draw_log(f, &r.log, ui.log_focus, ui.log_scroll, log);
}

/// The run's notice (escalated, paused, stalled, …), with the number of messages waiting in
/// the inbox appended.
fn banner(app: &App, r: &Run) -> Option<Line<'static>> {
    let base = banner_base(app, r);
    if r.inbox.is_empty() {
        return base;
    }
    let mut senders: Vec<&str> = Vec::new();
    for m in &r.inbox {
        if !senders.contains(&m.from.as_str()) {
            senders.push(m.from.as_str());
        }
    }
    let n = r.inbox.len();
    let plural = if n == 1 { "message" } else { "messages" };
    let waiting = format!(
        "✉ {n} {plural} from {} waiting for the orchestrator's next turn",
        senders.join(", ")
    );
    match base {
        Some(mut line) => {
            line.spans
                .push(Span::styled(format!(" · {waiting}"), theme::muted()));
            Some(line)
        }
        None => Some(Line::from(Span::styled(
            format!(" {waiting}"),
            theme::muted(),
        ))),
    }
}

fn banner_base(app: &App, r: &Run) -> Option<Line<'static>> {
    let k = |a| super::common::key_of(app, a);
    if r.blocker == Some(Blocker::Findings) {
        let n = r.findings_to_approve().len();
        return Some(Line::from(vec![
            Span::styled(" ◆ Review ", theme::bold(theme::BG).bg(theme::AMBER)),
            Span::styled(
                format!(
                    " {n} finding(s) wait for you: press {} to choose which to act on.",
                    k(Action::RunAnswer)
                ),
                Style::default().fg(theme::AMBER),
            ),
        ]));
    }
    if r.blocker == Some(Blocker::Escalation) {
        if let Some(err) = &r.syna.error {
            return Some(Line::from(vec![
                Span::styled(" ◆ Escalated ", theme::bold(theme::BG).bg(theme::AMBER)),
                Span::styled(
                    format!(
                        " syna review failed: {err}. {} decide: retry / built-in reviewer / gate / abort",
                        k(Action::RunAnswer)
                    ),
                    Style::default().fg(theme::AMBER),
                ),
            ]));
        }
        return Some(Line::from(vec![
            Span::styled(" ◆ Escalated ", theme::bold(theme::BG).bg(theme::AMBER)),
            Span::styled(
                format!(
                    " still blocking after round {}. {} decide: extra round / to gate / abort",
                    r.shown_round(),
                    k(Action::RunAnswer)
                ),
                Style::default().fg(theme::AMBER),
            ),
        ]));
    }
    if let Some(h) = crate::runs::active_halt(r) {
        let open = crate::runs::open_findings(r).len();
        let (name, text) = match h {
            ReviewHalt::BudgetReached => (
                " ◆ Budget reached ",
                format!(
                    " round {}/{} used, {open} blocking finding(s) still open. Decide at the gate.",
                    r.shown_round(),
                    app.max_rounds
                ),
            ),
            ReviewHalt::Stalled => (
                " ◆ Stalled ",
                if r.halt_note.is_empty() {
                    format!(
                        " no progress since the last review; {open} blocking finding(s) open. Decide at the gate."
                    )
                } else {
                    format!(
                        " {}; {open} blocking finding(s) open. Decide at the gate.",
                        r.halt_note
                    )
                },
            ),
        };
        return Some(Line::from(vec![
            Span::styled(name, theme::bold(theme::BG).bg(theme::AMBER)),
            Span::styled(text, Style::default().fg(theme::AMBER)),
        ]));
    }
    // The questions panel says it better for a stalled worker that is asking.
    if let Some(w) = r
        .workers
        .iter()
        .find(|w| w.status == WorkerStatus::Stalled && r.agent_question(&w.pane_id).is_none())
    {
        return Some(Line::from(Span::styled(
            format!(
                " ◆ {} went idle without reporting done. Attach ({}) or message it ({}).",
                w.name,
                k(Action::RunAttach),
                k(Action::RunMessage)
            ),
            Style::default().fg(theme::AMBER),
        )));
    }
    if r.paused {
        return Some(Line::from(Span::styled(
            format!(" ‖ Paused. {} resumes.", k(Action::RunPause)),
            theme::muted(),
        )));
    }
    None
}

/// The run's whole plan as popup lines: tasks grouped by worker with status, files and
/// detail, then unassigned tasks and any pending follow-up plan.
pub fn plan_lines(r: &Run, width: usize) -> Vec<Line<'static>> {
    let done = r
        .tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Done)
        .count();
    let mut out = vec![
        Line::from(Span::styled(
            format!(
                " {done}/{} tasks done · {} workers",
                r.tasks.len(),
                r.workers.len()
            ),
            theme::muted(),
        )),
        Line::from(""),
    ];
    let body_w = width.saturating_sub(4);
    let push_body = |out: &mut Vec<Line<'static>>, files: &[String], detail: &str| {
        if !files.is_empty() {
            for (i, l) in wrap_text(&format!("files: {}", files.join(", ")), body_w)
                .into_iter()
                .enumerate()
            {
                let l = if i == 0 { l } else { format!("       {l}") };
                out.push(Line::from(Span::styled(format!("    {l}"), theme::muted())));
            }
        }
        for para in detail.split('\n') {
            if para.trim().is_empty() {
                continue;
            }
            for l in wrap_text(para.trim(), body_w) {
                out.push(Line::from(Span::styled(format!("    {l}"), theme::text())));
            }
        }
        out.push(Line::from(""));
    };
    let tags = |model: Option<&str>, effort: Option<&str>| -> String {
        [model, effort]
            .into_iter()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("  {s}"))
            .collect()
    };
    let header = |out: &mut Vec<Line<'static>>, name: String, color, tags: String| {
        out.push(Line::from(vec![
            Span::styled(format!(" {name}"), theme::bold(color)),
            Span::styled(tags, theme::dim()),
        ]));
    };
    let task_line = |out: &mut Vec<Line<'static>>, status: Option<TaskStatus>, title: &str| {
        let (g, c) = match status {
            Some(TaskStatus::Done) => ("●", theme::GREEN),
            Some(TaskStatus::InProgress) => ("◐", theme::BLUE),
            _ => ("○", theme::MUTED),
        };
        out.push(Line::from(vec![
            Span::styled(format!("  {g} "), Style::default().fg(c)),
            Span::styled(title.to_string(), theme::bold(theme::TEXT)),
        ]));
    };
    for w in &r.workers {
        header(
            &mut out,
            w.name.clone(),
            theme::worker_color(w.status),
            tags(w.model.as_deref(), w.effort.as_deref()),
        );
        for t in r.tasks.iter().filter(|t| w.task_ids.contains(&t.id)) {
            task_line(&mut out, Some(t.status), &t.title);
            push_body(&mut out, &t.files, &t.detail);
        }
    }
    let unassigned: Vec<_> = r
        .tasks
        .iter()
        .filter(|t| !r.workers.iter().any(|w| w.task_ids.contains(&t.id)))
        .collect();
    if !unassigned.is_empty() {
        header(&mut out, "Unassigned".into(), theme::MUTED, String::new());
        for t in unassigned {
            task_line(&mut out, Some(t.status), &t.title);
            push_body(&mut out, &t.files, &t.detail);
        }
    }
    if let Some(p) = &r.pending_plan {
        header(
            &mut out,
            "Follow-up plan (waiting for you, F to review)".into(),
            theme::AMBER,
            String::new(),
        );
        for t in &p.tasks {
            let who = t
                .worker
                .map(|k| format!("w{k}"))
                .unwrap_or_else(|| "w?".into());
            task_line(&mut out, None, &t.title);
            out.last_mut().unwrap().spans.push(Span::styled(
                format!("  {who}{}", tags(t.model.as_deref(), t.effort.as_deref())),
                theme::dim(),
            ));
            push_body(&mut out, &t.files, &t.detail);
        }
    }
    out
}

/// Most lines the questions panel takes.
const QUESTION_MAX_H: u16 = 12;

/// Greedy word wrap to `width` columns; long words are split.
pub(crate) fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    for para in text.lines() {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let mut word = word.to_string();
            while word.chars().count() > width {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                let head: String = word.chars().take(width).collect();
                word = word.chars().skip(width).collect();
                out.push(head);
            }
            let used = cur.chars().count();
            if used > 0 && used + 1 + word.chars().count() > width {
                out.push(std::mem::take(&mut cur));
            }
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(&word);
        }
        out.push(cur);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out
}

/// The panel above the workers for the oldest question an agent is waiting on: who asks, the
/// text wrapped to `width`, lettered options and key hints. Empty when nobody asks.
fn question_lines(app: &App, r: &Run, focused: Option<usize>, width: usize) -> Vec<Line<'static>> {
    let Some(q) = crate::runs::shown_question(r, focused) else {
        return Vec::new();
    };
    let k = |a| super::common::key_of(app, a);
    let amber = Style::default().fg(theme::AMBER);
    let who = r.agent_name(&q.pane_id);
    let permission = q.kind == AskKind::Permission;
    let mut head = vec![Span::styled(
        if permission {
            format!(" ◆ {who} is waiting at a prompt in its pane")
        } else {
            format!(" ◆ {who} asks")
        },
        theme::bold(theme::AMBER),
    )];
    let more = r.agent_questions.len() - 1;
    if more > 0 {
        head.push(Span::styled(format!("  +{more} more"), theme::muted()));
    }
    let mut body: Vec<Line<'static>> = Vec::new();
    let inner = width.saturating_sub(3);
    if !permission || !q.text.is_empty() {
        for l in wrap_text(&q.text, inner) {
            body.push(Line::from(Span::styled(format!("   {l}"), theme::text())));
        }
    }
    for (i, o) in q.options.iter().enumerate() {
        let letter = (b'a' + (i % 26) as u8) as char;
        let o = truncate(o, inner.saturating_sub(4));
        body.push(Line::from(vec![
            Span::styled(format!("   {letter}) "), amber),
            Span::styled(o, theme::text()),
        ]));
    }
    let mut hints = vec![Span::raw("   ")];
    if !permission {
        hints.push(Span::styled(
            format!(" {} ", k(Action::RunAnswer)),
            theme::kbd(),
        ));
        hints.push(Span::styled(" answer  ", theme::muted()));
    }
    hints.push(Span::styled(
        format!(" {} ", k(Action::RunQuestionPane)),
        theme::kbd(),
    ));
    hints.push(Span::styled(" go to pane", theme::muted()));
    // Head and hints always show; the text and options give way to the max height.
    let room = (QUESTION_MAX_H as usize).saturating_sub(2);
    if body.len() > room {
        body.truncate(room.saturating_sub(1));
        body.push(Line::from(Span::styled("   …", theme::dim())));
    }
    let mut lines = vec![Line::from(head)];
    lines.extend(body);
    lines.push(Line::from(hints));
    lines
}

/// Most lines the follow-up panel takes.
const FOLLOW_UP_MAX_H: usize = 8;

/// The panel for a follow-up plan the orchestrator sent and that waits for the user (run and
/// gate screens): what it proposes, one line per task and the key to review it. Empty when
/// there is no pending plan.
pub fn follow_up_lines(app: &App, r: &Run, width: usize) -> Vec<Line<'static>> {
    let Some(plan) = r.pending_plan.as_ref() else {
        return Vec::new();
    };
    let n = plan.tasks.len();
    let mut head = vec![
        Span::styled(
            " ◆ Follow-up plan ",
            theme::bold(theme::BG).bg(theme::AMBER),
        ),
        Span::styled(
            format!(" the orchestrator proposed {n} more task(s) for this run and waits for you"),
            Style::default().fg(theme::AMBER),
        ),
    ];
    if plan.at > 0 {
        let age = crate::runs::fmt_elapsed(now_secs().saturating_sub(plan.at));
        head.push(Span::styled(format!("  · {age} ago"), theme::muted()));
    }
    // Head and hints always show; the tasks give way to the max height.
    let room = FOLLOW_UP_MAX_H - 2;
    let shown = if n > room { room - 1 } else { n };
    let mut lines = vec![Line::from(head)];
    for t in plan.tasks.iter().take(shown) {
        let tag = match t.worker {
            Some(w) => format!("w{w}"),
            None => "w?".into(),
        };
        let model = [t.model.as_deref(), t.effort.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let title_w = width.saturating_sub(3 + tag.chars().count() + 2 + model.chars().count() + 2);
        let mut spans = vec![
            Span::raw("   "),
            Span::styled(tag, Style::default().fg(theme::BLUE)),
            Span::raw("  "),
            Span::styled(truncate(&t.title, title_w.max(8)), theme::text()),
        ];
        if !model.is_empty() {
            spans.push(Span::styled(format!("  {model}"), theme::muted()));
        }
        lines.push(Line::from(spans));
    }
    if n > shown {
        lines.push(Line::from(Span::styled(
            format!("   …and {} more", n - shown),
            theme::dim(),
        )));
    }
    lines.push(Line::from(vec![
        Span::raw("   "),
        Span::styled(
            format!(" {} ", super::common::key_of(app, Action::RunAnswer)),
            theme::kbd(),
        ),
        Span::styled(" review and confirm or decline", theme::muted()),
    ]));
    lines
}

/// Inner lines of a worker card (task, live line, files, gauge, status, sparkline).
const CARD_LINES: u16 = 6;
/// A "doing now" line older than this is dimmed (the tool call is probably long done).
const DOING_FRESH_SECS: u64 = 20;

fn draw_workers(f: &mut Frame, app: &App, r: &Run, focused: Option<usize>, area: Rect) {
    if r.workers.is_empty() {
        let msg = match r.stage {
            Stage::Queued => "Waiting for a free worker slot.".to_string(),
            Stage::Intake | Stage::Plan => format!(
                "The orchestrator is {} ({} to attach).",
                if r.stage == Stage::Intake {
                    "gathering context"
                } else {
                    "planning tasks"
                },
                super::common::key_of(app, Action::RunOrchestrator)
            ),
            _ => "No workers.".into(),
        };
        let block = panel(Line::from(title("Workers")), false);
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(Line::from(Span::styled(msg, theme::muted())), inner);
        return;
    }
    let mut area = area;
    if let Some(hint) = other_changes(r)
        && area.height > 3
    {
        let row = Rect {
            y: area.y + area.height - 1,
            height: 1,
            ..area
        };
        f.render_widget(hint, row);
        area.height -= 1;
    }
    let now = now_secs();
    let n = r.workers.len().min(9);
    let cols = Layout::horizontal(vec![Constraint::Ratio(1, n as u32); n]).split(area);
    for (i, (w, rect)) in r.workers.iter().zip(cols.iter()).enumerate() {
        draw_worker_card(f, app, r, w, i, focused == Some(i), now, *rect);
    }
}

/// `other changes: 3 files +12 −0`, for changed files no worker owns (so totals add up).
fn other_changes(r: &Run) -> Option<Line<'static>> {
    let (files, add, del) = r.unattributed;
    (files > 0).then(|| {
        Line::from(vec![
            Span::styled(
                format!(
                    " other changes: {files} file{}  ",
                    if files == 1 { "" } else { "s" }
                ),
                theme::muted(),
            ),
            Span::styled(
                format!("+{add}"),
                Style::default().fg(theme::mix(theme::GREEN, theme::MUTED, 0.5)),
            ),
            Span::raw(" "),
            Span::styled(
                format!("−{del}"),
                Style::default().fg(theme::mix(theme::CORAL, theme::MUTED, 0.5)),
            ),
            Span::styled("  (not in any worker's plan)", theme::dim()),
        ])
    })
}

/// How long a worker has been at it (or took, once done); None if unknown.
fn worker_elapsed(w: &Worker, now: u64) -> Option<u64> {
    if w.started_at == 0 {
        return None;
    }
    let end = match (w.status, w.finished_at) {
        (WorkerStatus::Done, Some(t)) => t,
        _ => now,
    };
    Some(end.saturating_sub(w.started_at))
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[allow(clippy::too_many_arguments)]
fn draw_worker_card(
    f: &mut Frame,
    app: &App,
    r: &Run,
    w: &Worker,
    i: usize,
    is_focused: bool,
    now: u64,
    rect: Rect,
) {
    let color = theme::worker_color(w.status);
    let busy = matches!(
        w.status,
        WorkerStatus::Working | WorkerStatus::Rework | WorkerStatus::Starting
    );

    // Title: key, name, model tag; elapsed time on the right.
    let head = card_title(
        Some(i + 1),
        &w.name,
        &[w.model.as_deref(), w.effort.as_deref()],
    );
    let mut block = panel(head, is_focused);
    if let Some(secs) = worker_elapsed(w, now) {
        block = block.title(card_time(secs, w.status == WorkerStatus::Done));
    }
    if !is_focused {
        match w.status {
            WorkerStatus::Stalled => {
                block = block.border_style(Style::default().fg(theme::pulse(app.frame)))
            }
            WorkerStatus::Rework | WorkerStatus::Done => {
                block = block.border_style(Style::default().fg(color))
            }
            _ => {}
        }
    }
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    let width = inner.width as usize;

    // 1: task title(s) and a checklist count.
    let tasks: Vec<_> = r
        .tasks
        .iter()
        .filter(|t| w.task_ids.contains(&t.id))
        .collect();
    let names = tasks
        .iter()
        .map(|t| t.title.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let names = if names.is_empty() {
        "(no task)".to_string()
    } else {
        names
    };
    let task_line = if tasks.is_empty() {
        Line::from(Span::styled(
            truncate(&names, width),
            theme::bold(theme::TEXT),
        ))
    } else {
        let done = tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Done)
            .count();
        let count = format!(
            "  {done}/{} task{}",
            tasks.len(),
            if tasks.len() == 1 { "" } else { "s" }
        );
        let count_style = if done == tasks.len() {
            Style::default().fg(theme::GREEN)
        } else {
            theme::muted()
        };
        let room = width.saturating_sub(count.chars().count());
        Line::from(vec![
            Span::styled(truncate(&names, room), theme::bold(theme::TEXT)),
            Span::styled(count, count_style),
        ])
    };

    // 2: the live line: what it is doing right now (or its done summary).
    let showing_doing = (busy || w.status == WorkerStatus::Stalled) && !w.doing.is_empty();
    let live = if w.status == WorkerStatus::Done {
        let text = if w.note.is_empty() {
            "done".to_string()
        } else {
            w.note.clone()
        };
        Line::from(Span::styled(
            format!("✓ {}", truncate(&text, width.saturating_sub(2))),
            Style::default().fg(theme::GREEN),
        ))
    } else if showing_doing {
        let fresh = busy && now.saturating_sub(w.doing_at) <= DOING_FRESH_SECS;
        let (glyph, gstyle, tstyle) = if fresh {
            (
                theme::spinner(app.frame),
                Style::default().fg(color),
                theme::text(),
            )
        } else {
            ("·", theme::dim(), theme::dim())
        };
        Line::from(vec![
            Span::styled(format!("{glyph} "), gstyle),
            Span::styled(truncate(&w.doing, width.saturating_sub(2)), tstyle),
        ])
    } else if !w.note.is_empty() {
        Line::from(Span::styled(truncate(&w.note, width), theme::muted()))
    } else if w.status == WorkerStatus::Starting {
        Line::from(Span::styled(
            format!("{} starting up…", theme::spinner(app.frame)),
            theme::muted(),
        ))
    } else {
        Line::default()
    };

    // 3: files and lines, brighter while they are growing, then the latest file.
    let activity = app.worker_activity(&r.id, &w.id);
    let growing = activity.last().is_some_and(|v| *v > 0);
    let num = |c| {
        if growing {
            theme::bold(c)
        } else {
            Style::default().fg(c)
        }
    };
    let files = w.files_touched.len();
    let mut diff = vec![
        Span::styled(
            format!("{files} file{}  ", if files == 1 { "" } else { "s" }),
            theme::muted(),
        ),
        Span::styled(format!("+{}", w.diff.0), num(theme::GREEN)),
        Span::raw(" "),
        Span::styled(format!("−{}", w.diff.1), num(theme::CORAL)),
    ];
    if !w.last_file.is_empty() {
        let used: usize = diff
            .iter()
            .map(|s| s.content.chars().count())
            .sum::<usize>()
            + 3;
        if width > used + 3 {
            diff.push(Span::styled(
                format!(" · {}", truncate(basename(&w.last_file), width - used)),
                theme::dim(),
            ));
        }
    }

    // 5: status, findings to fix, and the note when the live line shows the tool call.
    let to_fix = r
        .blocking_findings()
        .filter(|x| x.worker.as_deref() == Some(w.id.as_str()))
        .count();
    let glyph = match w.status {
        WorkerStatus::Working | WorkerStatus::Rework => theme::spinner(app.frame),
        WorkerStatus::Stalled => "◆",
        WorkerStatus::Done => "✓",
        _ => "●",
    };
    let glyph_color = if w.status == WorkerStatus::Stalled {
        theme::pulse(app.frame)
    } else {
        color
    };
    let asking = r.agent_question(&w.pane_id).is_some();
    let (glyph, glyph_color) = if asking {
        ("◆", theme::AMBER)
    } else {
        (glyph, glyph_color)
    };
    let (label, label_color) = if asking {
        ("question", theme::AMBER)
    } else {
        (theme::worker_label(w.status), color)
    };
    let mut status = vec![
        Span::styled(format!("{glyph} "), Style::default().fg(glyph_color)),
        Span::styled(label, Style::default().fg(label_color)),
    ];
    if to_fix > 0 {
        status.push(Span::styled(
            format!(" · {to_fix} to fix"),
            Style::default().fg(theme::CORAL),
        ));
    }
    if w.status == WorkerStatus::Done
        && let Some(t) = w.finished_at
    {
        status.push(Span::styled(format!(" · at {}", clock(t)), theme::dim()));
    } else if showing_doing && !w.note.is_empty() {
        let used = status
            .iter()
            .map(|s| s.content.chars().count())
            .sum::<usize>()
            + 3;
        status.push(Span::styled(
            format!(" · {}", truncate(&w.note, width.saturating_sub(used))),
            theme::muted(),
        ));
    }

    // Short cards drop the sparkline first, then the status line.
    let h = inner.height;
    let mut lines = vec![
        task_line,
        live,
        Line::from(diff),
        Line::from(gauge(w.progress, width, color)),
    ];
    if h >= CARD_LINES - 1 {
        lines.push(Line::from(status));
    }
    if h >= CARD_LINES {
        lines.push(Line::from(sparkline(&activity, width, color)));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// Terminals at least this wide show the Setup panel next to the Reviewer; narrower ones put
/// it on its own row below.
const SETUP_MIN_WIDTH: u16 = 90;
/// Setup panel height: four lines plus the border.
const SETUP_H: u16 = 6;

/// The lines of the Setup panel: the choices made for this run.
fn setup_lines(app: &App, r: &Run) -> Vec<(&'static str, String)> {
    let base = base_label(r);
    let session = match &r.session_id {
        Some(sid) => app.state.session(sid),
        None => app
            .state
            .sessions
            .iter()
            .find(|s| s.run_id.as_deref() == Some(r.id.as_str())),
    };
    let workspace = if r.in_place {
        format!("project folder, on {base}")
    } else {
        match session.and_then(|s| s.worktree.as_ref()) {
            Some(w) => format!("worktree {} ({})", w.path.display(), w.branch),
            None => "worktree pending".into(),
        }
    };
    let plan = match (r.in_place, r.target) {
        (true, _) => format!("commit on {base}"),
        (false, Target::Pr) => format!("open a PR into {base}"),
        (false, Target::LocalMerge) => format!("merge into {base} locally"),
    };
    let review = match (r.skip_review, r.review_round) {
        (false, _) => format!(
            "on{}, up to {} rounds",
            match r.reviewer {
                RunReviewer::Builtin => String::new(),
                other => format!(" ({})", other.label()),
            },
            app.max_rounds
        ),
        (true, 0) => "off".into(),
        (true, _) => format!("off (turned off after round {})", r.shown_round()),
    };
    let source = match &r.source {
        Source::Linear { key } => format!("Linear {key}"),
        Source::Text => "text request".into(),
    };
    vec![
        ("Workspace", workspace),
        ("Merge plan", plan),
        ("Review", review),
        ("Source", source),
    ]
}

fn draw_setup(f: &mut Frame, app: &App, r: &Run, area: Rect) {
    let block = panel(Line::from(title("Setup")), false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let w = inner.width as usize;
    let lines: Vec<Line> = setup_lines(app, r)
        .into_iter()
        .map(|(k, v)| {
            let label = format!("{k:<11}");
            let room = w.saturating_sub(label.chars().count());
            Line::from(vec![
                Span::styled(label, theme::muted()),
                Span::styled(truncate(&v, room), theme::text()),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

/// What the reviewer is doing in the current round (status, live step, recent trail), or
/// its summary once the round ended. Empty when there is no round to show.
fn reviewer_lines(app: &App, r: &Run, width: usize, now: u64) -> Vec<Line<'static>> {
    let a = &r.reviewer_activity;
    if a.round == 0 || a.round != r.review_round {
        return vec![];
    }
    let shown = r.shown_round();
    if let Some(done) = a.finished_at {
        if !a.verdict {
            return vec![Line::from(Span::styled(
                truncate(
                    &format!("round {shown} ended without a verdict · {} steps", a.steps),
                    width,
                ),
                theme::muted(),
            ))];
        }
        let mut text = format!(
            "✓ round {shown} took {} · {} steps",
            fmt_span(done.saturating_sub(a.started_at)),
            a.steps
        );
        let mut color = theme::GREEN;
        let blocking = r.blocking_findings().count();
        if !r.reviewer_approved && blocking > 0 {
            text.push_str(&format!(" · {blocking} blocking"));
            color = theme::CORAL;
        }
        return vec![Line::from(Span::styled(
            truncate(&text, width),
            Style::default().fg(color),
        ))];
    }
    if r.stage != Stage::Review {
        return vec![];
    }
    if let Some(err) = r.syna.error.as_ref() {
        // Stopped and waiting on the user: no spinner, no ticking clock.
        let mut text = format!("✗ round {shown} failed · {} steps", a.steps);
        text.push_str(&format!(": {}", err.lines().next().unwrap_or_default()));
        return vec![Line::from(Span::styled(
            truncate(&text, width),
            Style::default().fg(theme::CORAL),
        ))];
    }
    // Asking, or an escalation (maybe about another pane): the review itself may go on.
    let asking = r
        .reviewer_pane
        .as_deref()
        .is_some_and(|p| r.agent_question(p).is_some())
        || matches!(r.blocker, Some(Blocker::Escalation | Blocker::Findings));
    let stage_color = theme::stage_color(Stage::Review);
    let (glyph, gcolor, label, lstyle) = if asking {
        (
            "◆",
            theme::AMBER,
            if matches!(r.blocker, Some(Blocker::Escalation | Blocker::Findings)) {
                "needs you".to_string()
            } else {
                "question".to_string()
            },
            Style::default().fg(theme::AMBER),
        )
    } else if r.paused {
        ("●", theme::DIM, "paused".to_string(), theme::dim())
    } else {
        (
            theme::spinner(app.frame),
            stage_color,
            format!("reviewing round {shown}"),
            Style::default().fg(stage_color),
        )
    };
    let status = format!(
        " · {} · {} steps",
        fmt_span(now.saturating_sub(a.started_at)),
        a.steps
    );
    let mut lines = vec![Line::from(vec![
        Span::styled(format!("{glyph} "), Style::default().fg(gcolor)),
        Span::styled(
            truncate(&label, width.saturating_sub(2)),
            lstyle.add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            truncate(&status, width.saturating_sub(label.chars().count() + 2)),
            theme::muted(),
        ),
    ])];
    if a.doing.is_empty() {
        let text = if r.reviewer == RunReviewer::Syna
            && r.syna.round == r.review_round
            && !r.syna.status.is_empty()
        {
            r.syna.status.clone()
        } else if now.saturating_sub(a.started_at) > 30 {
            // Some agents send no prompt-start hook, so their steps are never recorded.
            "working (no step detail)".to_string()
        } else {
            "starting up…".to_string()
        };
        lines.push(Line::from(Span::styled(
            truncate(&text, width),
            theme::muted(),
        )));
    } else {
        let fresh = !r.paused && now.saturating_sub(a.doing_at) <= DOING_FRESH_SECS;
        let (glyph, gstyle, tstyle) = if fresh {
            (
                theme::spinner(app.frame),
                Style::default().fg(stage_color),
                theme::text(),
            )
        } else {
            ("·", theme::dim(), theme::dim())
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{glyph} "), gstyle),
            Span::styled(truncate(&a.doing, width.saturating_sub(2)), tstyle),
        ]));
    }
    // Earlier steps, newest first.
    let earlier = a.recent.len().saturating_sub(1);
    for step in a.recent[..earlier].iter().rev() {
        lines.push(Line::from(Span::styled(
            format!("  {}", truncate(step, width.saturating_sub(2))),
            theme::dim(),
        )));
    }
    lines
}

fn draw_review(f: &mut Frame, app: &App, r: &Run, selected: usize, area: Rect) {
    let mut t = vec![title("Reviewer")];
    if r.reviewer == RunReviewer::Syna {
        t.push(Span::styled("· syna ", theme::muted()));
    }
    if let Some(h) = crate::runs::shown_halt(r, app.max_rounds) {
        t.push(Span::styled(
            format!("{} ", h.label()),
            Style::default().fg(theme::alert_color(r)),
        ));
    } else if r.shown_round() > 0 {
        t.push(Span::styled(
            format!("round {}/{} ", r.shown_round(), app.max_rounds),
            theme::muted(),
        ));
    }
    if r.reviewer_approved {
        t.push(Span::styled("approved ", Style::default().fg(theme::GREEN)));
    }
    let blocking = r.blocking_findings().count();
    if blocking > 0 {
        t.push(Span::styled(
            format!("{blocking} blocking "),
            Style::default().fg(theme::CORAL),
        ));
    }
    let block = panel(Line::from(t), false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let shown = shown_findings(r);
    let act = reviewer_lines(app, r, inner.width as usize, now_secs());
    // Keep a few rows for the findings (and their selection) when space is tight.
    let reserve = shown.len().min(3) as u16;
    let act_h = (act.len() as u16).min(inner.height.saturating_sub(reserve));
    let act: Vec<_> = act.into_iter().take(act_h as usize).collect();
    let (act_area, inner) = {
        let top = Rect {
            height: act_h,
            ..inner
        };
        let rest = Rect {
            y: inner.y + act_h,
            height: inner.height - act_h,
            ..inner
        };
        (top, rest)
    };
    if act_h > 0 {
        f.render_widget(Paragraph::new(act), act_area);
    }
    if shown.is_empty() {
        if act_h > 0 && r.stage == Stage::Review {
            return;
        }
        let msg = if r.stage == Stage::Review {
            if r.syna.status.is_empty() {
                "Reviewing…".to_string()
            } else {
                truncate(&r.syna.status, inner.width as usize)
            }
        } else if r.skip_review {
            "Review is off for this run.".to_string()
        } else {
            "No findings yet.".to_string()
        };
        f.render_widget(Line::from(Span::styled(msg, theme::muted())), inner);
        return;
    }
    let h = inner.height as usize;
    let offset = selected.saturating_sub(h.saturating_sub(1));
    let width = inner.width as usize;
    let lines: Vec<Line> = shown
        .iter()
        .enumerate()
        .skip(offset)
        .take(h)
        .map(|(i, fd)| {
            let is_sel = i == selected;
            let old = fd.round < r.review_round;
            let sev = fd.level();
            let mut color = theme::severity_color(fd.severity);
            let faded = fd.overridden || fd.muted || old;
            if faded {
                color = theme::DIM;
            }
            let worker = fd
                .worker
                .as_deref()
                .and_then(|id| r.worker(id))
                .map(|w| w.name.clone())
                .unwrap_or_else(|| "worker-1".into());
            let loc = match (&fd.file, fd.line) {
                (Some(file), Some(l)) => format!("{file}:{l} "),
                (Some(file), None) => format!("{file} "),
                _ => String::new(),
            };
            let mut text_style = if faded { theme::dim() } else { theme::text() };
            if fd.overridden {
                text_style = text_style.add_modifier(Modifier::CROSSED_OUT);
            }
            let prefix = format!("{} {sev:<8} ", if is_sel { "▶" } else { " " });
            let suffix = if fd.overridden {
                " (overridden)".to_string()
            } else if fd.muted {
                " (muted)".to_string()
            } else if old {
                format!(" (round {})", fd.round)
            } else {
                String::new()
            };
            let tail = format!(" → {worker}{suffix}");
            let tag = if fd.unresolved() { "unresolved " } else { "" };
            let room = width.saturating_sub(
                prefix.chars().count()
                    + tag.chars().count()
                    + loc.chars().count()
                    + tail.chars().count(),
            );
            let mut line = Line::from(vec![
                Span::styled(
                    prefix,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(tag, Style::default().fg(theme::AMBER)),
                Span::styled(loc, theme::muted()),
                Span::styled(truncate(&fd.text, room), text_style),
                Span::styled(tail, theme::dim()),
            ]);
            if is_sel {
                line = line.style(theme::selected());
            }
            line
        })
        .collect();
    for (k, line) in lines.into_iter().enumerate() {
        let row = Rect {
            y: inner.y + k as u16,
            height: 1,
            ..inner
        };
        if let Some(bg) = line.style.bg {
            f.buffer_mut().set_style(row, Style::default().bg(bg));
        }
        f.render_widget(line, row);
    }
}

fn who_color(who: &str) -> ratatui::style::Color {
    match who {
        "orchestrator" => theme::stage_color(Stage::Plan),
        "reviewer" => theme::stage_color(Stage::Review),
        "you" => theme::AMBER,
        "mimir" => theme::MUTED,
        _ => theme::BLUE,
    }
}

/// The activity log, newest line last (`scroll` lines up from it).
pub(super) fn draw_log(f: &mut Frame, log: &[LogEntry], focused: bool, scroll: usize, area: Rect) {
    let mut t = vec![title("Activity")];
    if focused {
        t.push(Span::styled("j/k scroll · esc done ", theme::muted()));
    } else if scroll > 0 {
        t.push(Span::styled(format!("↑ {scroll} "), theme::muted()));
    }
    let block = panel(Line::from(t), focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if log.is_empty() {
        f.render_widget(
            Line::from(Span::styled("Nothing yet.", theme::muted())),
            inner,
        );
        return;
    }
    let h = inner.height as usize;
    let end = log
        .len()
        .saturating_sub(scroll.min(log.len().saturating_sub(1)));
    let start = end.saturating_sub(h);
    let lines: Vec<Line> = log[start..end]
        .iter()
        .map(|e| {
            Line::from(vec![
                Span::styled(format!("{} ", clock(e.ts)), theme::dim()),
                Span::styled(
                    format!("{:<12} ", e.who),
                    Style::default().fg(who_color(&e.who)),
                ),
                Span::styled(e.text.clone(), theme::text()),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::Severity;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render(app: &App, r: &Run, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw_workers(f, app, r, None, f.area()))
            .unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        if std::env::var_os("MIMIR_DUMP_RENDER").is_some() {
            println!("===== worker cards {w}x{h} =====\n{out}");
        }
        out
    }

    #[test]
    fn worker_cards_show_live_and_done_work() {
        let app = crate::app::tests::app_with(crate::sidebar::tests::factory_state());
        let mut r = app
            .state
            .runs
            .iter()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap()
            .clone();
        let now = now_secs();
        r.workers.truncate(2);
        let w = &mut r.workers[0];
        w.status = WorkerStatus::Working;
        w.model = Some("opus".into());
        w.effort = Some("high".into());
        w.started_at = now - 372;
        w.doing = "$ pnpm test --filter web".into();
        w.doing_at = now - 2;
        w.last_file = "apps/web/src/board.tsx".into();
        w.note = "wiring the board".into();
        let w = &mut r.workers[1];
        w.status = WorkerStatus::Done;
        w.started_at = now - 600;
        w.finished_at = Some(now - 60);
        w.note = "built the settings tab".into();
        w.doing = "$ cargo test".into();
        r.unattributed = (3, 12, 1);

        let s = render(&app, &r, 120, CARD_LINES + 3);
        assert!(s.contains("worker-1 opus high"), "{s}");
        assert!(s.contains("6m12s"), "{s}");
        assert!(s.contains("$ pnpm test --filter web"), "{s}");
        assert!(s.contains("· board.tsx"), "{s}");
        assert!(
            s.contains("· wiring the board"),
            "note moves to the status line: {s}"
        );
        assert!(s.contains("9m00s"), "done: finished - started: {s}");
        assert!(s.contains("✓ built the settings tab"), "{s}");
        assert!(
            !s.contains("$ cargo test"),
            "done cards show the summary: {s}"
        );
        assert!(s.contains("other changes: 3 files  +12 −1"), "{s}");
        assert!(s.contains("0/1 task"), "{s}");

        // Short areas drop the sparkline, then the status line, but keep the live line.
        r.unattributed = (0, 0, 0);
        let s = render(&app, &r, 120, CARD_LINES + 1);
        assert!(s.contains("$ pnpm test"), "{s}");
        assert!(s.contains("working"), "{s}");
        let s = render(&app, &r, 120, CARD_LINES);
        assert!(s.contains("$ pnpm test"), "{s}");
        assert!(!s.contains("working"), "{s}");

        // A stale tool call stays visible but is no longer \"live\".
        r.workers[0].doing_at = now - 120;
        let s = render(&app, &r, 120, CARD_LINES + 2);
        assert!(s.contains("· $ pnpm test"), "{s}");
    }

    #[test]
    fn setup_panel_lists_run_choices() {
        let app = crate::app::tests::app_with(crate::sidebar::tests::factory_state());
        let mut r = app
            .state
            .runs
            .iter()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap()
            .clone();
        let draw_it = |r: &Run| {
            let mut term = Terminal::new(TestBackend::new(60, 6)).unwrap();
            term.draw(|f| draw_setup(f, &app, r, f.area())).unwrap();
            let buf = term.backend().buffer().clone();
            let mut out = String::new();
            for y in 0..6 {
                for x in 0..60 {
                    out.push_str(buf[(x, y)].symbol());
                }
                out.push('\n');
            }
            out
        };
        r.base = "main".into();
        let s = draw_it(&r);
        assert!(s.contains("Setup"), "{s}");
        assert!(s.contains("worktree"), "{s}");
        assert!(s.contains("Merge plan"), "{s}");
        assert!(
            s.contains("PR into main") || s.contains("merge into main"),
            "{s}"
        );
        assert!(s.contains("on, up to"), "{s}");
        r.skip_review = true;
        r.review_round = 2;
        assert!(draw_it(&r).contains("off (turned off after round 2)"));
        r.in_place = true;
        let s = draw_it(&r);
        assert!(s.contains("project folder, on main"), "{s}");
        assert!(s.contains("commit on main"), "{s}");
    }

    #[test]
    fn inbox_banner_shows_waiting_messages() {
        let app = crate::app::tests::app_with(crate::sidebar::tests::factory_state());
        let mut r = app
            .state
            .runs
            .iter()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap()
            .clone();
        r.paused = false;
        assert!(banner(&app, &r).is_none());
        r.inbox.push(mimir_core::factory::InboxMessage {
            from: "grafana".into(),
            text: "baseline p95 is 240ms".into(),
            at: 0,
        });
        let b = banner(&app, &r).expect("inbox banner");
        let text: String = b.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(text.contains("waiting for the orchestrator"), "{text}");
        assert!(text.contains("grafana"), "{text}");
        // A paused run keeps its own banner and still shows the waiting message.
        r.paused = true;
        let b = banner(&app, &r).expect("paused banner");
        let text: String = b.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(text.contains("Paused"), "{text}");
        assert!(text.contains("waiting for the orchestrator"), "{text}");
    }

    fn render_review(app: &App, r: &Run, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw_review(f, app, r, 0, f.area())).unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn review_title_uses_shown_round_and_halt_label() {
        let mut app = crate::app::tests::app_with(crate::sidebar::tests::factory_state());
        app.max_rounds = 3;
        let mut r = app.state.runs[0].clone();
        r.review_round = 8;
        r.round_base = 5;
        let s = render_review(&app, &r, 80, 6);
        assert!(s.contains("round 3/3"), "{s}");
        assert!(!s.contains("8/3"), "{s}");
        // A run saved past its budget by an older engine never shows a counter above max.
        r.round_base = 0;
        let s = render_review(&app, &r, 80, 6);
        assert!(s.contains("budget reached") && !s.contains("8/3"), "{s}");
        r.round_base = 5;
        r.review_halt = Some(mimir_core::factory::ReviewHalt::Stalled);
        r.blocker = Some(Blocker::Gate);
        let s = render_review(&app, &r, 80, 6);
        assert!(s.contains("stalled"), "{s}");
        assert!(!s.contains("/3"), "{s}");
        r.halt_note = "only findings already sent were raised in review round 2".into();
        let b = banner(&app, &r).expect("halt banner");
        let text: String = b.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(
            text.contains("Stalled") && text.contains("already sent"),
            "{text}"
        );
        assert!(!text.contains("did not change"), "{text}");
        r.review_halt = Some(mimir_core::factory::ReviewHalt::BudgetReached);
        let b = banner(&app, &r).expect("halt banner");
        let text: String = b.spans.iter().map(|s| s.content.to_string()).collect();
        assert!(
            text.contains("Budget reached") && text.contains("3/3"),
            "{text}"
        );
    }

    #[test]
    fn reviewer_panel_shows_live_activity() {
        let app = crate::app::tests::app_with(crate::sidebar::tests::factory_state());
        let mut r = app
            .state
            .runs
            .iter()
            .find(|r| r.id == "r1aaaaaa")
            .unwrap()
            .clone();
        let now = now_secs();
        r.findings.clear();
        r.stage = Stage::Review;
        r.paused = false;
        r.review_round = 1;
        r.reviewer_approved = false;
        r.reviewer_activity = mimir_core::factory::ReviewerActivity {
            round: 1,
            started_at: now - 120,
            finished_at: None,
            doing: "$ cargo test".into(),
            doing_at: now - 1,
            recent: vec!["reading src/a.rs".into(), "$ cargo test".into()],
            steps: 7,
            armed: true,
            verdict: true,
        };
        let s = render_review(&app, &r, 80, 8);
        assert!(s.contains("reviewing round 1"), "{s}");
        assert!(s.contains("$ cargo test"), "{s}");
        assert!(s.contains("reading src/a.rs"), "{s}");
        assert!(s.contains("7 steps"), "{s}");
        assert!(!s.contains("Reviewing…"), "{s}");

        // An escalation keeps the live view but is flagged; a syna failure stops it.
        r.blocker = Some(Blocker::Escalation);
        let s = render_review(&app, &r, 80, 8);
        assert!(s.contains("needs you"), "{s}");
        assert!(s.contains("$ cargo test"), "{s}");
        assert!(!s.contains("failed"), "{s}");
        r.syna.error = Some("socket closed".into());
        let s = render_review(&app, &r, 80, 8);
        assert!(s.contains("round 1 failed"), "{s}");
        assert!(!s.contains("reviewing round"), "{s}");
        r.blocker = None;
        r.syna.error = None;

        // Squeezed: the findings keep rows next to the activity.
        r.findings = vec![mimir_core::factory::Finding {
            id: "f1".into(),
            severity: Severity::Blocking,
            worker: None,
            file: Some("src/a.rs".into()),
            line: Some(1),
            text: "needle".into(),
            round: 1,
            overridden: false,
            sent: false,
            repeat_of: None,
            level: None,
            muted: false,
        }];
        let s = render_review(&app, &r, 80, 5);
        assert!(s.contains("needle"), "{s}");
        r.findings.clear();

        r.reviewer_activity.finished_at = Some(now - 20);
        r.reviewer_activity.verdict = false;
        r.stage = Stage::Gate;
        let s = render_review(&app, &r, 80, 8);
        assert!(s.contains("without a verdict"), "{s}");
        assert!(!s.contains("took"), "{s}");
        r.reviewer_activity.verdict = true;
        let s = render_review(&app, &r, 80, 8);
        assert!(s.contains("round 1 took 1m40s"), "{s}");
        assert!(!s.contains("reviewing round"), "{s}");

        r.review_round = 0;
        r.reviewer_activity.round = 0;
        assert!(reviewer_lines(&app, &r, 80, now).is_empty());
    }
}
