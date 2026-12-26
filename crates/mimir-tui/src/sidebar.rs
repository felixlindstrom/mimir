//! Sidebar model: a "Usage" entry (always), a "Board" entry and a "Needs you" group (when
//! there are runs), a "Recent" group (the most recently used sessions and runs, when any are
//! visible), then runs and manual sessions grouped by project, with collapsible groups.

use crate::factory::Run;
use crate::model::{AppState, Id, RecentRef, Session};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    /// The agent plan usage view (always the first row).
    Usage,
    /// The overview board.
    Board,
    /// A non-selectable group header ("Needs you", "Recent").
    Group {
        title: String,
        count: usize,
    },
    /// A run in the "Needs you" group (the same run also appears under its project).
    Inbox {
        run_id: Id,
    },
    /// A session or run in the "Recent" group (the same item also appears under its project).
    Recent {
        item: RecentRef,
    },
    Project {
        id: Id,
        name: String,
        count: usize,
        collapsed: bool,
    },
    Run {
        id: Id,
        project_id: Id,
    },
    Session {
        id: Id,
        project_id: Id,
    },
}

/// What the sidebar cursor is on. Normally a run or session; a project header when its
/// group is collapsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sel {
    Usage,
    /// The settings page. It has no sidebar row (opened with `g s` or the palette), so
    /// `step` from it starts at the top.
    Settings,
    Board,
    Inbox(Id),
    /// A row of the "Recent" group.
    Recent(RecentRef),
    Project(Id),
    Run(Id),
    Session(Id),
}

impl Sel {
    /// The run this selection shows, if any.
    pub fn run_id(&self) -> Option<&Id> {
        match self {
            Sel::Inbox(id) | Sel::Run(id) | Sel::Recent(RecentRef::Run(id)) => Some(id),
            _ => None,
        }
    }
    /// The manual session this selection shows, if any.
    pub fn session_id(&self) -> Option<&Id> {
        match self {
            Sel::Session(id) | Sel::Recent(RecentRef::Session(id)) => Some(id),
            _ => None,
        }
    }
    /// The same item's row in the project list (a "Recent" row maps to its session/run;
    /// everything else, including "Needs you" rows, is unchanged).
    pub fn canonical(&self) -> Sel {
        match self {
            Sel::Recent(RecentRef::Session(id)) => Sel::Session(id.clone()),
            Sel::Recent(RecentRef::Run(id)) => Sel::Run(id.clone()),
            s => s.clone(),
        }
    }
}

/// Most entries shown in the "Recent" group.
pub const RECENT_ROWS: usize = 5;

/// Whether a recent entry resolves to an item listed in the project list.
fn recent_visible(state: &AppState, r: &RecentRef, show_archived: bool) -> bool {
    match r {
        RecentRef::Session(id) => state.session(id).is_some_and(|s| {
            (show_archived || !s.archived)
                && s.run_id.as_deref().is_none_or(|r| state.run(r).is_none())
        }),
        RecentRef::Run(id) => state
            .run(id)
            .is_some_and(|r| show_archived || !r.is_closed()),
    }
}

/// Manual sessions of a project: sessions backing a (known) run are listed as that run.
pub fn visible_sessions<'a>(
    state: &'a AppState,
    project_id: &'a str,
    show_archived: bool,
) -> impl Iterator<Item = &'a Session> + 'a {
    state.sessions.iter().filter(move |s| {
        s.project_id == project_id
            && (show_archived || !s.archived)
            && s.run_id.as_deref().is_none_or(|r| state.run(r).is_none())
    })
}

/// Runs of a project, open first. Closed runs (archived / failed / discarded) only
/// show with `show_archived`.
pub fn visible_runs<'a>(
    state: &'a AppState,
    project_id: &str,
    show_archived: bool,
) -> Vec<&'a Run> {
    let mut runs: Vec<&Run> = state
        .runs
        .iter()
        .filter(|r| r.project_id == project_id && (show_archived || !r.is_closed()))
        .collect();
    runs.sort_by_key(|r| r.is_closed());
    runs
}

/// Build sidebar rows. Projects without visible runs or sessions are omitted. Sessions
/// and runs whose project is unknown are grouped under a synthetic header.
/// `recent` (most recent first) feeds the "Recent" group, which lists at most
/// [`RECENT_ROWS`] entries that are visible in the project list (collapsed or not).
pub fn build_rows(
    state: &AppState,
    collapsed: &HashSet<Id>,
    show_archived: bool,
    recent: &[RecentRef],
) -> Vec<Row> {
    let mut rows = vec![Row::Usage];
    if !state.runs.is_empty() {
        rows.push(Row::Board);
        let needs = state.runs_needing_you();
        if !needs.is_empty() {
            rows.push(Row::Group {
                title: "Needs you".into(),
                count: needs.len(),
            });
            rows.extend(needs.iter().map(|r| Row::Inbox {
                run_id: r.id.clone(),
            }));
        }
    }
    let recent: Vec<&RecentRef> = recent
        .iter()
        .filter(|r| recent_visible(state, r, show_archived))
        .take(RECENT_ROWS)
        .collect();
    if !recent.is_empty() {
        rows.push(Row::Group {
            title: "Recent".into(),
            count: recent.len(),
        });
        rows.extend(recent.into_iter().map(|r| Row::Recent { item: r.clone() }));
    }
    let mut project_ids: Vec<(Id, String)> = state
        .projects
        .iter()
        .map(|p| (p.id.clone(), p.name.clone()))
        .collect();
    let orphans = state
        .sessions
        .iter()
        .map(|s| &s.project_id)
        .chain(state.runs.iter().map(|r| &r.project_id));
    for pid in orphans {
        if !project_ids.iter().any(|(id, _)| id == pid) {
            project_ids.push((pid.clone(), "(unknown project)".into()));
        }
    }
    for (pid, name) in project_ids {
        let runs = visible_runs(state, &pid, show_archived);
        let sessions: Vec<&Session> = visible_sessions(state, &pid, show_archived).collect();
        if sessions.is_empty() && runs.is_empty() {
            continue;
        }
        let is_collapsed = collapsed.contains(&pid);
        rows.push(Row::Project {
            id: pid.clone(),
            name,
            count: runs.len() + sessions.len(),
            collapsed: is_collapsed,
        });
        if !is_collapsed {
            for r in runs {
                rows.push(Row::Run {
                    id: r.id.clone(),
                    project_id: pid.clone(),
                });
            }
            for s in sessions {
                rows.push(Row::Session {
                    id: s.id.clone(),
                    project_id: pid.clone(),
                });
            }
        }
    }
    rows
}

impl Row {
    pub fn sel(&self) -> Option<Sel> {
        Some(match self {
            Row::Usage => Sel::Usage,
            Row::Board => Sel::Board,
            Row::Group { .. } => return None,
            Row::Inbox { run_id } => Sel::Inbox(run_id.clone()),
            Row::Recent { item } => Sel::Recent(item.clone()),
            Row::Project { id, .. } => Sel::Project(id.clone()),
            Row::Run { id, .. } => Sel::Run(id.clone()),
            Row::Session { id, .. } => Sel::Session(id.clone()),
        })
    }
    /// Rows the cursor can land on: everything but group headers and expanded projects.
    pub fn selectable(&self) -> bool {
        match self {
            Row::Project { collapsed, .. } => *collapsed,
            Row::Group { .. } => false,
            _ => true,
        }
    }
}

/// The first selectable row that isn't the usage view (where the cursor lands by default),
/// or the usage row when there is nothing else.
pub fn default_sel(rows: &[Row]) -> Option<Sel> {
    rows.iter()
        .filter(|r| r.selectable() && !matches!(r, Row::Usage))
        .find_map(Row::sel)
        .or_else(|| step(rows, None, 0))
}

/// Where the cursor should go when the row at `old_idx` of `old_rows` vanished: the nearest
/// selectable row that is still selectable in `new_rows`, preferring the rows below
/// (the one that took its place) over the rows above.
pub fn nearest_sel(old_rows: &[Row], old_idx: usize, new_rows: &[Row]) -> Option<Sel> {
    let alive = |r: &Row| {
        r.selectable()
            .then(|| r.sel())
            .flatten()
            .filter(|s| row_index(new_rows, s).is_some_and(|i| new_rows[i].selectable()))
    };
    let below = old_rows.iter().skip(old_idx + 1);
    let above = old_rows.iter().take(old_idx).rev();
    below.chain(above).find_map(alive)
}

pub fn row_index(rows: &[Row], sel: &Sel) -> Option<usize> {
    rows.iter().position(|r| r.sel().as_ref() == Some(sel))
}

/// Move the cursor by `delta` selectable rows (no wrap-around).
pub fn step(rows: &[Row], sel: Option<&Sel>, delta: i32) -> Option<Sel> {
    let selectable: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].selectable()).collect();
    if selectable.is_empty() {
        return None;
    }
    let cur = sel.and_then(|s| row_index(rows, s));
    let pos = match cur.and_then(|c| selectable.iter().position(|&i| i == c)) {
        Some(p) => (p as i32 + delta).clamp(0, selectable.len() as i32 - 1) as usize,
        None => 0,
    };
    rows[selectable[pos]].sel()
}

/// The first selectable row of the project header at `h`.
fn project_entry(rows: &[Row], h: usize) -> Option<Sel> {
    if rows[h].selectable() {
        rows[h].sel()
    } else {
        rows.get(h + 1).and_then(Row::sel)
    }
}

/// Jump to the first selectable row of the next (`delta`=1) or previous (-1) project.
pub fn step_project(rows: &[Row], sel: Option<&Sel>, delta: i32) -> Option<Sel> {
    let headers: Vec<usize> = (0..rows.len())
        .filter(|&i| matches!(rows[i], Row::Project { .. }))
        .collect();
    if headers.is_empty() {
        return None;
    }
    let cur_row = sel.and_then(|s| row_index(rows, s)).unwrap_or(0);
    let cur_h = headers
        .iter()
        .rposition(|&h| h <= cur_row)
        .map(|i| i as i32)
        .unwrap_or(-1);
    let target = (cur_h + delta).clamp(0, headers.len() as i32 - 1) as usize;
    project_entry(rows, headers[target])
}

/// First selectable row of the `n`th (1-based) project.
pub fn nth_project(rows: &[Row], n: usize) -> Option<Sel> {
    let h = (0..rows.len())
        .filter(|&i| matches!(rows[i], Row::Project { .. }))
        .nth(n.checked_sub(1)?)?;
    project_entry(rows, h)
}

/// First run or session row of a project (None when collapsed or empty).
pub fn first_in_project(rows: &[Row], project_id: &str) -> Option<Sel> {
    rows.iter().find_map(|r| match r {
        Row::Run { project_id: p, .. } | Row::Session { project_id: p, .. } if p == project_id => {
            r.sel()
        }
        _ => None,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::factory::*;
    use crate::model::*;
    use std::path::PathBuf;

    pub fn pane(id: &str, status: Status, agent: Option<&str>) -> Pane {
        Pane {
            id: id.into(),
            kind: match agent {
                Some(a) => PaneKind::Agent {
                    agent: a.into(),
                    agent_session_id: None,
                },
                None => PaneKind::Shell,
            },
            cwd: PathBuf::from("/tmp"),
            title: String::new(),
            status,
            last_output: 0,
            context_tokens: None,
            tokens: Default::default(),
            command: None,
        }
    }

    pub fn session(id: &str, pid: &str, title: &str, status: Status) -> Session {
        Session {
            id: id.into(),
            project_id: pid.into(),
            title: title.into(),
            worktree: None,
            panes: vec![pane(&format!("{id}-p1"), status, Some("claude"))],
            created_at: 0,
            archived: false,
            run_id: None,
            hub: None,
        }
    }

    pub fn fake_state() -> AppState {
        let proj = |id: &str, name: &str| Project {
            id: id.into(),
            name: name.into(),
            path: PathBuf::from(format!("/src/{name}")),
            default_agent: "claude".into(),
        };
        let mut archived = session("s4", "p1", "old thing", Status::Exited);
        archived.archived = true;
        let mut refactor = session("s2", "p1", "refactor ui", Status::Working);
        refactor.worktree = Some(Worktree {
            path: PathBuf::from("/wt/refactor-ui"),
            branch: "mimir/refactor-ui".into(),
            created_branch: true,
        });
        refactor.panes.push(pane("s2-p2", Status::Idle, None));
        AppState {
            projects: vec![proj("p1", "shop"), proj("p2", "api"), proj("p3", "empty")],
            sessions: vec![
                session("s1", "p1", "fix login", Status::Waiting),
                refactor,
                session("s3", "p2", "add metrics", Status::Idle),
                archived,
            ],
            ui: UiState::default(),
            ..Default::default()
        }
    }

    pub fn run(id: &str, pid: &str, title: &str, stage: Stage) -> Run {
        let mut r = Run::new(id.into(), pid.into(), title.into());
        r.created_at = 1_000;
        r.stage_times = vec![(Stage::Queued, 1_000)];
        r.set_stage(stage, 1_100);
        r
    }

    fn worker(id: &str, name: &str, pane: &str, status: WorkerStatus, progress: u8) -> Worker {
        Worker {
            id: id.into(),
            name: name.into(),
            pane_id: pane.into(),
            task_ids: vec![format!("t-{id}")],
            status,
            progress,
            note: format!("{name} note"),
            files_touched: vec![format!("src/{name}.rs")],
            diff: (120, 8),
            model: None,
            effort: None,
            doing: String::new(),
            doing_at: 0,
            started_at: 0,
            finished_at: None,
            last_file: String::new(),
        }
    }

    fn run_session(id: &str, pid: &str, run_id: &str, panes: &[(&str, &str)]) -> Session {
        let mut s = session(id, pid, run_id, Status::Working);
        s.run_id = Some(run_id.into());
        s.worktree = Some(Worktree {
            path: PathBuf::from(format!("/wt/{run_id}")),
            branch: format!("mimir/{run_id}"),
            created_branch: true,
        });
        s.panes = panes
            .iter()
            .map(|(pid, title)| Pane {
                title: title.to_string(),
                ..pane(pid, Status::Working, Some("claude"))
            })
            .collect();
        s
    }

    /// `fake_state` plus factory runs:
    /// - r1 "rate limiting" (shop): Build, two workers, round-1 findings
    /// - r2 "dark mode" (shop): Intake, blocked on two questions (needs you)
    /// - r3 "metrics PR" (api): at the gate (needs you, waiting longest)
    /// - r4 (api): Done (landed, still open: shown with a checkmark)
    /// - r5 (shop): Queued
    pub fn factory_state() -> AppState {
        let mut st = fake_state();
        let mut r1 = run("r1aaaaaa", "p1", "Add rate limiting", Stage::Build);
        r1.session_id = Some("rs1".into());
        r1.orchestrator_pane = Some("r1-orch".into());
        r1.reviewer_pane = Some("r1-rev".into());
        r1.tasks = vec![
            Task {
                id: "t-w1".into(),
                title: "Limiter middleware".into(),
                detail: String::new(),
                files: vec![],
                worker: Some("w1".into()),
                status: TaskStatus::InProgress,
            },
            Task {
                id: "t-w2".into(),
                title: "Config and docs".into(),
                detail: String::new(),
                files: vec![],
                worker: Some("w2".into()),
                status: TaskStatus::InProgress,
            },
        ];
        r1.workers = vec![
            worker("w1", "worker-1", "r1-w1", WorkerStatus::Rework, 60),
            worker("w2", "worker-2", "r1-w2", WorkerStatus::Working, 30),
        ];
        r1.review_round = 1;
        r1.findings = vec![
            Finding {
                id: "f1".into(),
                severity: Severity::Blocking,
                worker: Some("w1".into()),
                file: Some("src/limit.rs".into()),
                line: Some(42),
                text: "Limiter is not shared across threads".into(),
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
                worker: Some("w2".into()),
                file: None,
                line: None,
                text: "Typo in docs".into(),
                round: 1,
                overridden: false,
                sent: false,
                repeat_of: None,
                level: None,
                muted: false,
            },
            Finding {
                id: "f3".into(),
                severity: Severity::Blocking,
                worker: Some("w2".into()),
                file: None,
                line: None,
                text: "Missing test".into(),
                round: 1,
                overridden: true,
                sent: false,
                repeat_of: None,
                level: None,
                muted: false,
            },
        ];
        r1.log("orchestrator", "planned 2 tasks", 1_200);
        r1.log("reviewer", "round 1: 1 blocking", 1_300);

        let mut r2 = run("r2bbbbbb", "p1", "Dark mode", Stage::Intake);
        r2.session_id = Some("rs2".into());
        r2.orchestrator_pane = Some("r2-orch".into());
        r2.blocker = Some(Blocker::Questions);
        r2.figured_out = vec!["Theme lives in web/theme.ts".into()];
        r2.questions = vec![
            Question {
                id: "q1".into(),
                text: "Follow the OS setting?".into(),
                options: vec!["yes".into(), "no, toggle only".into()],
                answer: None,
            },
            Question {
                id: "q2".into(),
                text: "Which pages first?".into(),
                options: vec![],
                answer: None,
            },
        ];
        r2.stage_times.push((Stage::Intake, 1_500));

        let mut r3 = run("r3cccccc", "p2", "Metrics PR", Stage::Gate);
        r3.session_id = Some("rs3".into());
        r3.blocker = Some(Blocker::Gate);
        r3.workers = vec![worker(
            "w1",
            "worker-1",
            "r3-w1",
            WorkerStatus::Stopped,
            100,
        )];
        r3.pr_draft = PrDraft {
            title: "Add request metrics".into(),
            body: "Adds metrics.\n\nAssumptions: none".into(),
        };
        r3.checks = vec![
            Check {
                kind: CheckKind::Tests,
                state: CheckState::Pass,
                detail: String::new(),
            },
            Check {
                kind: CheckKind::Lint,
                state: CheckState::Fail,
                detail: "2 warnings".into(),
            },
            Check {
                kind: CheckKind::Migration,
                state: CheckState::Warn,
                detail: "migrations/0003.sql".into(),
            },
        ];
        r3.review_round = 1;
        r3.reviewer_approved = true;
        r3.stage_times = vec![(Stage::Queued, 1_000), (Stage::Gate, 1_050)];

        let r4 = run("r4dddddd", "p2", "Old run", Stage::Done);
        let r5 = run("r5eeeeee", "p1", "Queued thing", Stage::Queued);

        st.sessions.push(run_session(
            "rs1",
            "p1",
            "r1aaaaaa",
            &[
                ("r1-orch", "orchestrator"),
                ("r1-w1", "worker-1"),
                ("r1-w2", "worker-2"),
                ("r1-rev", "reviewer"),
            ],
        ));
        st.sessions.push(run_session(
            "rs2",
            "p1",
            "r2bbbbbb",
            &[("r2-orch", "orchestrator")],
        ));
        st.sessions.push(run_session("rs3", "p2", "r3cccccc", &[]));
        st.runs = vec![r1, r2, r3, r4, r5];
        st.worker_slots = 3;
        st
    }

    #[test]
    fn rows_with_runs() {
        let st = factory_state();
        let rows = build_rows(&st, &HashSet::new(), false, &[]);
        let sels: Vec<Option<Sel>> = rows.iter().map(Row::sel).collect();
        let run = |id: &str| Some(Sel::Run(id.into()));
        let sess = |id: &str| Some(Sel::Session(id.into()));
        assert_eq!(
            sels,
            vec![
                Some(Sel::Usage),
                Some(Sel::Board),
                None, // Needs you
                Some(Sel::Inbox("r3cccccc".into())),
                Some(Sel::Inbox("r2bbbbbb".into())),
                Some(Sel::Project("p1".into())),
                run("r1aaaaaa"),
                run("r2bbbbbb"),
                run("r5eeeeee"),
                sess("s1"),
                sess("s2"),
                Some(Sel::Project("p2".into())),
                run("r3cccccc"),
                run("r4dddddd"),
                sess("s3"),
            ]
        );
        assert!(matches!(&rows[2], Row::Group { count: 2, .. }));
        assert!(matches!(&rows[5], Row::Project { count: 5, .. }));
        assert_eq!(default_sel(&rows), Some(Sel::Board));
        // Run sessions are not listed as manual sessions.
        assert!(!sels.contains(&sess("rs1")));
        // Closed runs (archived Done, Discarded) only show with the archived toggle.
        let mut st2 = st;
        let mut ar = self::tests::run("r6ffffff", "p2", "Archived", Stage::Done);
        ar.archived = true;
        let dis = self::tests::run("r7gggggg", "p2", "Dropped", Stage::Discarded);
        st2.runs.extend([ar, dis]);
        let hidden = build_rows(&st2, &HashSet::new(), false, &[]);
        assert!(!hidden.iter().any(|r| r.sel() == run("r6ffffff")));
        assert!(!hidden.iter().any(|r| r.sel() == run("r7gggggg")));
        assert!(hidden.iter().any(|r| r.sel() == run("r4dddddd")));
        let all = build_rows(&st2, &HashSet::new(), true, &[]);
        assert!(all.iter().any(|r| r.sel() == run("r6ffffff")));
        assert!(all.iter().any(|r| r.sel() == run("r7gggggg")));
        // Stepping skips the group header; J from the top lands in the first project.
        assert_eq!(
            step(&rows, Some(&Sel::Board), 1),
            Some(Sel::Inbox("r3cccccc".into()))
        );
        assert_eq!(
            step_project(&rows, Some(&Sel::Board), 1).as_ref(),
            run("r1aaaaaa").as_ref()
        );
        assert_eq!(nth_project(&rows, 2), run("r3cccccc"));
        assert_eq!(first_in_project(&rows, "p2"), run("r3cccccc"));
    }

    #[test]
    fn recent_group() {
        let mut st = factory_state();
        let mut ar = self::tests::run("r6ffffff", "p2", "Archived", Stage::Done);
        ar.archived = true;
        st.runs.push(ar);
        let ses = |id: &str| RecentRef::Session(id.into());
        let run = |id: &str| RecentRef::Run(id.into());
        let recent = vec![
            ses("s3"),
            run("r6ffffff"), // closed: hidden
            ses("nope"),     // unknown
            ses("rs1"),      // backs a run: listed as the run
            ses("s4"),       // archived
            run("r1aaaaaa"),
            ses("s1"),
            run("r4dddddd"),
            ses("s2"),
            run("r5eeeeee"), // sixth visible: over the cap
        ];
        // Collapsed projects don't hide their items from Recent.
        let collapsed: HashSet<Id> = ["p1".to_string()].into();
        let rows = build_rows(&st, &collapsed, false, &recent);
        let g = rows
            .iter()
            .position(|r| matches!(r, Row::Group { title, .. } if title == "Recent"))
            .unwrap();
        assert_eq!(
            rows[g],
            Row::Group {
                title: "Recent".into(),
                count: 5
            }
        );
        // After "Needs you", before the projects.
        assert!(matches!(rows[g - 1], Row::Inbox { .. }));
        let items: Vec<RecentRef> = rows[g + 1..g + 6]
            .iter()
            .map(|r| match r {
                Row::Recent { item } => item.clone(),
                r => panic!("{r:?}"),
            })
            .collect();
        assert_eq!(
            items,
            vec![
                ses("s3"),
                run("r1aaaaaa"),
                ses("s1"),
                run("r4dddddd"),
                ses("s2")
            ]
        );
        assert!(matches!(rows[g + 6], Row::Project { .. }));
        // The project list is unchanged.
        let plain = build_rows(&st, &collapsed, false, &[]);
        assert_eq!(&rows[g + 6..], &plain[g..]);
        // Stepping off the last Recent row enters the project list; the header is skipped.
        assert_eq!(
            step(&rows, Some(&Sel::Recent(ses("s2"))), 1),
            Some(Sel::Project("p1".into()))
        );
        assert_eq!(
            step(&rows, Some(&Sel::Recent(ses("s3"))), -1),
            Some(Sel::Inbox("r2bbbbbb".into()))
        );
        assert_eq!(
            step_project(&rows, Some(&Sel::Recent(ses("s3"))), 1),
            Some(Sel::Project("p1".into()))
        );
        assert_eq!(nth_project(&rows, 2), Some(Sel::Run("r3cccccc".into())));
        // Archived items show with the archived toggle.
        let all = build_rows(&st, &collapsed, true, &recent);
        assert!(all.contains(&Row::Recent {
            item: run("r6ffffff")
        }));
        assert!(all.contains(&Row::Recent { item: ses("s4") }));
        // Nothing visible: no group.
        let rows = build_rows(&st, &collapsed, false, &[ses("nope"), ses("s4")]);
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, Row::Group { title, .. } if title == "Recent"))
        );
        assert_eq!(rows, plain);
    }

    #[test]
    fn sel_helpers() {
        let r = Sel::Recent(RecentRef::Run("r1".into()));
        assert_eq!(r.run_id(), Some(&"r1".to_string()));
        assert_eq!(r.session_id(), None);
        assert_eq!(r.canonical(), Sel::Run("r1".into()));
        let s = Sel::Recent(RecentRef::Session("s1".into()));
        assert_eq!(s.session_id(), Some(&"s1".to_string()));
        assert_eq!(s.run_id(), None);
        assert_eq!(s.canonical(), Sel::Session("s1".into()));
        assert_eq!(Sel::Inbox("r1".into()).canonical(), Sel::Inbox("r1".into()));
        assert_eq!(
            Sel::Session("s1".into()).session_id(),
            Some(&"s1".to_string())
        );
    }

    #[test]
    fn grouping_and_collapse() {
        let st = fake_state();
        let rows = build_rows(&st, &HashSet::new(), false, &[]);
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0], Row::Usage);
        assert!(matches!(&rows[1], Row::Project { name, count: 2, .. } if name == "shop"));
        assert_eq!(rows[2].sel().unwrap(), Sel::Session("s1".into()));
        assert_eq!(rows[3].sel().unwrap(), Sel::Session("s2".into()));
        assert!(matches!(&rows[4], Row::Project { name, count: 1, .. } if name == "api"));
        // p3 has no sessions: hidden.
        assert!(
            !rows
                .iter()
                .any(|r| r.sel() == Some(Sel::Project("p3".into())))
        );

        let with_archived = build_rows(&st, &HashSet::new(), true, &[]);
        assert_eq!(with_archived.len(), 7);

        let collapsed: HashSet<Id> = ["p1".to_string()].into();
        let rows = build_rows(&st, &collapsed, false, &[]);
        assert_eq!(rows.len(), 4);
        assert!(rows[1].selectable());
    }

    #[test]
    fn archived_only_project_hidden_unless_showing_archived() {
        let mut st = fake_state();
        let mut a = session("s5", "p3", "archived", Status::Exited);
        a.archived = true;
        st.sessions.push(a);
        let p3 = Sel::Project("p3".into());
        assert!(
            !build_rows(&st, &HashSet::new(), false, &[])
                .iter()
                .any(|r| r.sel().as_ref() == Some(&p3))
        );
        assert!(
            build_rows(&st, &HashSet::new(), true, &[])
                .iter()
                .any(|r| r.sel().as_ref() == Some(&p3))
        );
    }

    #[test]
    fn stepping() {
        let st = fake_state();
        let rows = build_rows(&st, &HashSet::new(), false, &[]);
        let s1 = Sel::Session("s1".into());
        assert_eq!(step(&rows, Some(&s1), 1), Some(Sel::Session("s2".into())));
        // Up from the first session reaches the usage row, which is the top.
        assert_eq!(step(&rows, Some(&s1), -1), Some(Sel::Usage));
        assert_eq!(step(&rows, Some(&Sel::Usage), -1), Some(Sel::Usage));
        assert_eq!(
            step(&rows, Some(&Sel::Session("s3".into())), 1),
            Some(Sel::Session("s3".into()))
        );
        assert_eq!(
            step_project(&rows, Some(&s1), 1),
            Some(Sel::Session("s3".into()))
        );
        assert_eq!(
            step_project(&rows, Some(&Sel::Session("s3".into())), -1),
            Some(s1)
        );
        assert_eq!(step(&rows, None, 1), Some(Sel::Usage));
        assert_eq!(default_sel(&rows), Some(Sel::Session("s1".into())));
        // With nothing else, the usage row is the default.
        assert_eq!(
            default_sel(&build_rows(
                &AppState::default(),
                &HashSet::new(),
                false,
                &[]
            )),
            Some(Sel::Usage)
        );
    }
    #[test]
    fn nearest_sel_prefers_below_then_above() {
        let old = build_rows(&fake_state(), &Default::default(), false, &[]);
        let sel_of = |id: &str| row_index(&old, &Sel::Session(id.into())).unwrap();
        let mut st = fake_state();
        st.sessions[1].archived = true; // s2
        let new = build_rows(&st, &Default::default(), false, &[]);
        // s2 gone: s3 (below, skipping api's non-selectable header) takes over.
        assert_eq!(
            nearest_sel(&old, sel_of("s2"), &new),
            Some(Sel::Session("s3".into()))
        );
        st.sessions[2].archived = true; // s3 gone too
        let new = build_rows(&st, &Default::default(), false, &[]);
        // Last item removed: the one above.
        assert_eq!(
            nearest_sel(&old, sel_of("s3"), &new),
            Some(Sel::Session("s1".into()))
        );
    }

    #[test]
    fn nearest_sel_none_when_nothing_survives() {
        let old = build_rows(&fake_state(), &Default::default(), false, &[]);
        let idx = row_index(&old, &Sel::Session("s1".into())).unwrap();
        assert_eq!(nearest_sel(&old, idx, &[]), None);
        assert_eq!(nearest_sel(&[], 0, &old), None);
    }
}
