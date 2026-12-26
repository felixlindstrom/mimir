//! Pure helpers over runs shared by key handling (`app`) and drawing (`ui`): which screen
//! a run opens on, board filtering/columns, worker lanes and time formatting.

use crate::factory::{AgentQuestion, Blocker, Finding, Question, Run, Stage, WorkerStatus};
use crate::model::{AppState, Id};

/// The screen a run opens on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunScreen {
    Run,
    Intake,
    Gate,
}

pub fn screen_for(r: &Run) -> RunScreen {
    match r.blocker {
        Some(Blocker::Questions) => RunScreen::Intake,
        Some(Blocker::Gate) => RunScreen::Gate,
        _ if r.stage == Stage::Gate => RunScreen::Gate,
        _ => RunScreen::Run,
    }
}

/// Findings in display order: newest round first.
pub fn shown_findings(r: &Run) -> Vec<&Finding> {
    let mut v: Vec<&Finding> = r.findings.iter().collect();
    v.sort_by_key(|f| std::cmp::Reverse(f.round));
    v
}

/// Unanswered intake questions in order.
pub fn open_questions(r: &Run) -> Vec<&Question> {
    r.open_questions().collect()
}

/// The review halt to show: only while the run waits at the gate with it.
pub fn active_halt(r: &Run) -> Option<crate::factory::ReviewHalt> {
    r.review_halt.filter(|_| r.blocker == Some(Blocker::Gate))
}

/// The halt to show: the one at the gate, or "budget reached" for a run saved past its
/// budget by an older engine (`max` is the configured round budget).
pub fn shown_halt(r: &Run, max: u8) -> Option<crate::factory::ReviewHalt> {
    active_halt(r).or_else(|| {
        (max > 0 && !r.stage.is_finished() && r.shown_round() > max)
            .then_some(crate::factory::ReviewHalt::BudgetReached)
    })
}

/// Blocking findings still open (the engine's rule, shared with the gate check).
pub fn open_findings(r: &Run) -> Vec<&Finding> {
    r.open_findings()
}

/// Why a run needs you, for inbox rows.
pub fn attention_reason(r: &Run) -> &'static str {
    if r.pending_plan.is_some() {
        return "follow-up plan";
    }
    match r.blocker {
        Some(Blocker::Questions) => "questions",
        Some(Blocker::Gate) if active_halt(r).is_some() => active_halt(r).unwrap().label(),
        Some(Blocker::Gate) if r.target == crate::factory::Target::LocalMerge => "ready to merge",
        Some(Blocker::Gate) => "ready for PR",
        Some(Blocker::Escalation) => "needs override",
        Some(Blocker::Findings) => "findings to approve",
        None if !r.waiting_panes.is_empty() => "waiting for input",
        None if !r.agent_questions.is_empty() => "question",
        None if r.workers.iter().any(|w| w.status == WorkerStatus::Stalled) => "worker stalled",
        None => "",
    }
}

/// The oldest question an agent of the run is waiting on.
pub fn oldest_question(r: &Run) -> Option<&AgentQuestion> {
    r.agent_questions.iter().min_by_key(|q| q.at)
}

/// The question the run screen acts on: the focused worker's own, else the oldest.
pub fn shown_question(r: &Run, focused: Option<usize>) -> Option<&AgentQuestion> {
    focused
        .and_then(|i| r.workers.get(i))
        .and_then(|w| r.agent_question(&w.pane_id))
        .or_else(|| oldest_question(r))
}

/// Board filter as stored in `FactoryUi`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Project(Id),
    NeedsMe,
}

pub fn filter_of(st: &AppState) -> Filter {
    let f = &st.ui.factory;
    if f.needs_me_only {
        Filter::NeedsMe
    } else if let Some(p) = &f.project_filter {
        Filter::Project(p.clone())
    } else {
        Filter::All
    }
}

/// Next filter in the cycle all → each project with runs → needs me → all.
pub fn next_filter(st: &AppState) -> Filter {
    let projects: Vec<&Id> = st
        .projects
        .iter()
        .map(|p| &p.id)
        .filter(|id| st.runs.iter().any(|r| &r.project_id == *id))
        .collect();
    match filter_of(st) {
        Filter::All => projects
            .first()
            .map(|p| Filter::Project((*p).clone()))
            .unwrap_or(Filter::NeedsMe),
        Filter::Project(cur) => {
            let i = projects.iter().position(|p| **p == cur);
            match i.and_then(|i| projects.get(i + 1)) {
                Some(p) => Filter::Project((*p).clone()),
                None => Filter::NeedsMe,
            }
        }
        Filter::NeedsMe => Filter::All,
    }
}

pub fn filter_label(st: &AppState) -> String {
    match filter_of(st) {
        Filter::All => "all".into(),
        Filter::Project(p) => st.project(&p).map(|p| p.name.clone()).unwrap_or(p),
        Filter::NeedsMe => "needs me".into(),
    }
}

/// Runs passing the board filter. Finished runs only with `include_finished`.
pub fn board_runs(st: &AppState, include_finished: bool) -> Vec<&Run> {
    let f = filter_of(st);
    st.runs
        .iter()
        .filter(|r| include_finished || !r.is_closed())
        .filter(|r| match &f {
            Filter::All => true,
            Filter::Project(p) => &r.project_id == p,
            Filter::NeedsMe => r.needs_you(),
        })
        .collect()
}

/// Kanban columns (`Stage::BOARD`), each a list of runs.
pub fn kanban(st: &AppState) -> Vec<Vec<&Run>> {
    let runs = board_runs(st, false);
    Stage::BOARD
        .iter()
        .map(|s| runs.iter().copied().filter(|r| r.stage == *s).collect())
        .collect()
}

/// View 2: the inbox (needing you, oldest first) followed by every run row.
pub fn pipeline_items(st: &AppState, include_finished: bool) -> (Vec<&Run>, Vec<&Run>) {
    let runs = board_runs(st, include_finished);
    let mut inbox: Vec<&Run> = runs.iter().copied().filter(|r| r.needs_you()).collect();
    inbox.sort_by_key(|r| r.stage_since());
    (inbox, runs)
}

/// Runs shown on the timeline: those active at some point in the last 24 hours.
pub fn timeline_runs(st: &AppState, now: u64) -> Vec<&Run> {
    board_runs(st, true)
        .into_iter()
        .filter(|r| !r.is_closed() || r.stage_since() + 24 * 3600 >= now)
        .collect()
}

/// A row in the worker-lanes view.
#[derive(Clone, Debug, PartialEq)]
pub struct Lane {
    pub name: String,
    /// (run id, text) of what it's doing now.
    pub now: Option<(Id, String)>,
    /// What it'll do next, if known.
    pub next: Option<(Id, String)>,
    /// The worker busy in this lane, if it's a worker slot: (run id, worker id).
    pub worker: Option<(Id, Id)>,
}

/// Orchestrator, reviewer and one lane per worker slot.
pub fn lanes(st: &AppState, slots: usize) -> Vec<Lane> {
    let active: Vec<&Run> = st.runs.iter().filter(|r| !r.is_closed()).collect();
    let queued: Vec<&Run> = active
        .iter()
        .copied()
        .filter(|r| r.stage == Stage::Queued)
        .collect();
    let item = |r: &Run, what: &str| {
        (
            r.id.clone(),
            format!("{} {} · {what}", r.short_id(), r.title),
        )
    };
    let mut out = vec![];
    let orch = active
        .iter()
        .find(|r| matches!(r.stage, Stage::Intake | Stage::Plan));
    out.push(Lane {
        name: "orchestrator".into(),
        now: orch.map(|r| item(r, r.label())),
        next: queued.first().map(|r| item(r, "queued")),
        worker: None,
    });
    let reviewing = active.iter().find(|r| r.stage == Stage::Review);
    let building = active.iter().find(|r| r.stage == Stage::Build);
    out.push(Lane {
        name: "reviewer".into(),
        now: reviewing.map(|r| item(r, &format!("round {}", r.shown_round().max(1)))),
        next: building.map(|r| item(r, "after build")),
        worker: None,
    });
    let mut busy: Vec<(Id, String)> = vec![];
    let mut busy_workers: Vec<(Id, Id)> = vec![];
    for r in &active {
        if r.active_workers() == 0 {
            continue;
        }
        for w in r
            .workers
            .iter()
            .filter(|w| w.status != WorkerStatus::Stopped)
        {
            let task = r
                .tasks
                .iter()
                .find(|t| w.task_ids.contains(&t.id))
                .map(|t| t.title.clone())
                .unwrap_or_else(|| w.note.clone());
            busy.push((
                r.id.clone(),
                format!("{} {} · {task} · {}%", r.short_id(), w.name, w.progress),
            ));
            busy_workers.push((r.id.clone(), w.id.clone()));
        }
    }
    let mut next = queued.iter().skip(1);
    for i in 0..slots.max(busy.len()) {
        let now = busy.get(i).cloned();
        let label = if i < slots {
            format!("slot {}", i + 1)
        } else {
            format!("slot {} (over)", i + 1)
        };
        out.push(Lane {
            name: label,
            next: if now.is_none() {
                next.next().map(|r| item(r, "queued"))
            } else {
                None
            },
            now,
            worker: busy_workers.get(i).cloned(),
        });
    }
    out
}

/// "45s", "12m", "1h05m", "3d".
pub fn fmt_elapsed(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d", secs / 86400),
    }
}

/// A duration with seconds precision under an hour: `45s`, `6m12s`, `1h05m`.
pub fn fmt_span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// Local UTC offset in seconds (via libc's localtime).
pub fn local_offset(at: u64) -> i64 {
    let t = at as libc::time_t;
    // SAFETY: localtime_r writes into the zeroed `tm` we own.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return 0;
        }
        tm.tm_gmtoff as i64
    }
}

/// "HH:MM" in local time.
pub fn clock(ts: u64) -> String {
    let local = ts as i64 + local_offset(ts);
    let day = local.rem_euclid(86400);
    format!("{:02}:{:02}", day / 3600, day % 3600 / 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar::tests::factory_state;

    #[test]
    fn screens_and_reasons() {
        let st = factory_state();
        assert_eq!(screen_for(st.run("r1aaaaaa").unwrap()), RunScreen::Run);
        assert_eq!(screen_for(st.run("r2bbbbbb").unwrap()), RunScreen::Intake);
        assert_eq!(screen_for(st.run("r3cccccc").unwrap()), RunScreen::Gate);
        assert_eq!(attention_reason(st.run("r2bbbbbb").unwrap()), "questions");
    }

    #[test]
    fn open_findings_are_current_round_roots_and_halt_needs_the_gate() {
        use crate::factory::{Finding, ReviewHalt, Severity};
        let mk = |id: &str, round: u8, repeat_of: Option<&str>| Finding {
            id: id.into(),
            severity: Severity::Blocking,
            file: None,
            line: None,
            text: id.into(),
            worker: None,
            round,
            overridden: false,
            sent: true,
            repeat_of: repeat_of.map(Into::into),
            level: None,
            muted: false,
        };
        let mut st = factory_state();
        let r = st.runs.iter_mut().find(|r| r.id == "r3cccccc").unwrap();
        r.review_round = 3;
        r.findings = vec![
            mk("a", 1, None),
            mk("b", 1, None),
            mk("b2", 2, Some("b")),
            mk("b3", 3, Some("b2")),
        ];
        let ids: Vec<_> = open_findings(r).iter().map(|f| f.id.clone()).collect();
        assert_eq!(ids, vec!["b".to_string()]);
        r.review_halt = Some(ReviewHalt::Stalled);
        r.blocker = Some(Blocker::Gate);
        assert!(active_halt(r).is_some());
        r.blocker = None;
        assert!(active_halt(r).is_none());
    }

    #[test]
    fn halted_gate_reason() {
        use crate::factory::ReviewHalt;
        let mut st = factory_state();
        let r = st.runs.iter_mut().find(|r| r.id == "r3cccccc").unwrap();
        r.review_halt = Some(ReviewHalt::BudgetReached);
        assert_eq!(attention_reason(r), "budget reached");
        r.review_halt = Some(ReviewHalt::Stalled);
        assert_eq!(attention_reason(r), "stalled");
        r.review_halt = None;
        assert_eq!(attention_reason(r), "ready for PR");
    }

    #[test]
    fn question_outranks_stalled_and_joins_the_inbox() {
        use crate::factory::{AgentQuestion, AskKind};
        let mut st = factory_state();
        assert_eq!(attention_reason(st.run("r1aaaaaa").unwrap()), "");
        let r = st.runs.iter_mut().find(|r| r.id == "r1aaaaaa").unwrap();
        r.workers[0].status = WorkerStatus::Stalled;
        assert_eq!(attention_reason(r), "worker stalled");
        for (pane, at) in [("p2", 20), ("p1", 10)] {
            r.agent_questions.push(AgentQuestion {
                pane_id: pane.into(),
                kind: AskKind::Stopped,
                text: "?".into(),
                options: vec![],
                at,
            });
        }
        assert_eq!(attention_reason(r), "question");
        assert_eq!(oldest_question(r).unwrap().pane_id, "p1");
        let (inbox, _) = pipeline_items(&st, false);
        assert!(inbox.iter().any(|r| r.id == "r1aaaaaa"));
    }

    #[test]
    fn filters_and_columns() {
        let mut st = factory_state();
        assert_eq!(board_runs(&st, false).len(), 5); // landed r4 stays open
        let cols = kanban(&st);
        assert_eq!(cols[0].len(), 1); // queued
        assert_eq!(cols[3].len(), 1); // build
        // all -> shop -> api -> needs me -> all
        let mut seen = vec![];
        for _ in 0..4 {
            let f = next_filter(&st);
            seen.push(f.clone());
            st.ui.factory.project_filter = match &f {
                Filter::Project(p) => Some(p.clone()),
                _ => None,
            };
            st.ui.factory.needs_me_only = f == Filter::NeedsMe;
            if f == Filter::NeedsMe {
                assert_eq!(board_runs(&st, false).len(), 2);
            }
        }
        assert_eq!(
            seen,
            vec![
                Filter::Project("p1".into()),
                Filter::Project("p2".into()),
                Filter::NeedsMe,
                Filter::All
            ]
        );
    }

    #[test]
    fn worker_lanes() {
        let st = factory_state();
        let l = lanes(&st, 3);
        assert_eq!(l.len(), 5);
        assert!(l[0].now.as_ref().unwrap().1.contains("Dark mode"));
        assert!(
            l[2].now
                .as_ref()
                .unwrap()
                .1
                .contains("worker-1 · Limiter middleware · 60%")
        );
        assert!(l[4].now.is_none());
        assert_eq!(fmt_elapsed(3725), "1h02m");
    }
}
