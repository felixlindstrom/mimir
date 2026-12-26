//! Pure pipeline transitions: `step(&mut Run, Event, &EngineCfg, now) -> Vec<Effect>`.
//!
//! No I/O: the engine only mutates the `Run` (stage, blocker, workers, findings, log …)
//! and returns the effects the daemon must execute (spawn/prompt/kill panes, run checks,
//! create the PR). Pane ids are allocated here so the run refers to them right away; the
//! daemon creates the panes with exactly those ids.
//!
//! Pipeline: Queued → Intake (orchestrator) → Plan → Build (workers) ⇄ Review (reviewer,
//! at most `max_review_rounds`) → Gate (manual) → Done. The user can block/unblock at
//! intake (questions), on escalation and at the gate.

use super::prompts;
use super::{
    AgentQuestion, AnswerMode, AskKind, Blocker, Check, CheckKind, CheckState, DiffCheck,
    EscalationAction, FINDING_LEVELS, Finding, GateAction, InboxMessage, PendingPlan, PlannedTask,
    PrDraft, Question, Report, ReportFinding, ReviewHalt, Role, Run, RunReviewer, Severity, Stage,
    Target, Task, TaskStatus, Worker, WorkerStatus, finding_level, highest_effort, strongest_model,
};
use crate::model::{Id, new_id};

/// Inputs the engine needs besides the run itself.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineCfg {
    /// Build/review rounds before escalating to the user.
    pub max_review_rounds: u8,
    /// Worker slots free right now (shared by all runs).
    pub free_slots: usize,
    /// Base branch for diffs and the PR (used in reviewer prompts).
    pub base: String,
    /// A worker whose pane context exceeds this many tokens gets a fresh pane for its next
    /// review round. 0 disables it.
    pub fresh_worker_after: u64,
    /// Latest context size (tokens) per pane id, as far as known.
    pub pane_context: std::collections::HashMap<Id, u64>,
    /// Review levels (`FINDING_LEVELS`) the run acts on; findings at other levels are
    /// recorded muted.
    pub act_on: Vec<String>,
}

impl Default for EngineCfg {
    fn default() -> Self {
        EngineCfg {
            max_review_rounds: 3,
            free_slots: 3,
            base: "main".into(),
            fresh_worker_after: 0,
            pane_context: Default::default(),
            act_on: FINDING_LEVELS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

/// Something that happened to a run.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Scheduler: a slot is free, start the queued run (Queued → Intake).
    Start,
    /// `mimir report` from one of the run's panes.
    Report {
        pane_id: Id,
        report: Report,
    },
    /// One of the run's agent panes finished its turn (agent hook `Stop`).
    /// `last_message`: the agent's last message of that turn, if known.
    PaneIdle {
        pane_id: Id,
        last_message: Option<String>,
    },
    /// An agent of the run stopped at a question or prompt in its pane.
    AgentAsked {
        pane_id: Id,
        kind: AskKind,
        text: String,
        options: Vec<String>,
    },
    /// An agent is working again: its pending question (if any) is gone.
    AgentResumed {
        pane_id: Id,
    },
    /// The user answered an agent's question from the run screen.
    AnswerAgent {
        pane_id: Id,
        text: String,
    },
    AnswerIntake {
        answers: Vec<(Id, String)>,
        mode: AnswerMode,
    },
    OverrideFinding {
        finding_id: Id,
    },
    /// The user answered `Blocker::Findings`: the findings in `skip` are overridden (with
    /// their original and repeats), the rest of the round's findings go to the workers.
    ApproveFindings {
        skip: Vec<Id>,
    },
    MessageAgent {
        pane_id: Id,
        text: String,
    },
    /// The daemon says the orchestrator may take its waiting `mimir send` messages now
    /// (after a resume, or when a restarted orchestrator came up). `orchestrator_busy`
    /// as in `SendToOrchestrator`: then nothing is typed and the next `PaneIdle` flushes.
    FlushInbox {
        orchestrator_busy: bool,
    },
    /// `mimir send` from outside the run. `orchestrator_busy`: the daemon saw the
    /// orchestrator pane Working, Waiting, still starting or not created yet.
    SendToOrchestrator {
        from: String,
        text: String,
        orchestrator_busy: bool,
    },
    FullReview,
    /// Change the run's options mid-run (None = unchanged).
    SetOptions {
        skip_review: Option<bool>,
        approve_findings: Option<bool>,
        target: Option<Target>,
    },
    Pause,
    Resume,
    Abort,
    Gate(GateAction),
    Escalation(EscalationAction),
    /// The user confirmed (`accept`) or declined the orchestrator's follow-up plan
    /// (`run.pending_plan`).
    FollowUp {
        accept: bool,
    },
    /// The user archived a finished run by hand: stop its orchestrator, archive its
    /// session and hide it.
    Archive,
    /// Gate checks finished (merged by kind into `run.checks`).
    ChecksDone {
        checks: Vec<Check>,
    },
    /// The PR was created (`url` None in dry-run mode).
    PrCreated {
        url: Option<String>,
    },
    PrFailed {
        error: String,
    },
    /// The run's branch was merged into the base branch `into` locally (`commit`: the new
    /// short sha of the base, None in dry-run mode).
    Merged {
        into: String,
        commit: Option<String>,
    },
    MergeFailed {
        error: String,
    },
    /// The local merge found the base branch moved on since the run started (the run's
    /// branch no longer contains it): the orchestrator merges it in, resolving conflicts.
    BaseMoved,
    /// A daemon-side step failed. `fatal`: the run cannot continue (→ Failed); otherwise
    /// the user is asked (escalation).
    Failed {
        error: String,
        fatal: bool,
    },
    /// A line for the activity log from the daemon.
    Log {
        who: String,
        text: String,
    },
    /// syna accepted the review of `round` as `iteration` of review `review_id`.
    SynaSubmitted {
        round: u8,
        review_id: String,
        iteration: u32,
    },
    /// A progress line of the running syna iteration.
    SynaProgress {
        line: String,
    },
    /// The syna iteration reviewing `round` finished with these (mapped) findings.
    SynaDone {
        round: u8,
        verdict: String,
        findings: Vec<ReportFinding>,
    },
    /// The syna review of `round` failed (syna unreachable, iteration failed/cancelled).
    SynaFailed {
        round: u8,
        error: String,
    },
    /// Reply to `Effect::HashDiff`: the worktree diff's fingerprint (None: the daemon could
    /// not hash it; the review round proceeds).
    DiffHashed {
        hash: Option<String>,
    },
}

impl Event {
    /// Events whose effects run even while the run is paused (direct user actions).
    pub fn bypasses_pause(&self) -> bool {
        matches!(
            self,
            Event::MessageAgent { .. } | Event::AnswerAgent { .. } | Event::Abort | Event::Resume
        )
    }
}

/// What the daemon must do.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Create the run's session and worktree (sets `run.session_id`).
    CreateSession,
    /// Start an agent pane with this id in the run's session (resuming it if the pane
    /// already exists). `prompt` is the initial prompt; the system prompt comes from the role.
    SpawnPane {
        pane_id: Id,
        role: Role,
        name: String,
        prompt: String,
    },
    /// Type a prompt into a pane (restarting/resuming it with the prompt if it isn't running).
    SendPrompt { pane_id: Id, text: String },
    /// Answer a question dialog open in a pane: dismiss it and type the answer (falls back
    /// to `SendPrompt` when the pane isn't running).
    AnswerDialog { pane_id: Id, text: String },
    /// Kill a pane's process (the pane and its agent session id are kept for resume).
    KillPane { pane_id: Id },
    /// Stop a pane that no role owns any more and remove it from the run's session (a
    /// worker's pane replaced by a fresh one).
    RetirePane { pane_id: Id },
    /// Run the gate checks (tests, lint, migration); reply with `Event::ChecksDone`.
    RunChecks,
    /// Recompute the per-worker diff stats.
    RefreshDiff,
    /// Compute the fingerprint of the run's worktree diff against the merge-base (tracked +
    /// untracked changes); reply with `Event::DiffHashed`.
    HashDiff,
    /// Commit, push and open the PR; reply with `Event::PrCreated` / `Event::PrFailed`.
    CreatePr {
        title: String,
        body: String,
        draft: bool,
    },
    /// Commit the run's work, then land the branch on the base branch locally if it
    /// contains the base; reply with `Event::Merged` / `Event::MergeFailed`, or
    /// `Event::BaseMoved` when the base must be merged in first.
    MergeLocal { title: String, body: String },
    /// Archive the run's session (worktree kept on disk).
    Archive,
    /// Have syna review `round`: submit the run's review when it has none yet
    /// (`run.syna.review_id`), else `rereview` it. Reply with `Event::SynaSubmitted`, then
    /// `Event::SynaProgress` lines and `Event::SynaDone` / `Event::SynaFailed`.
    SynaReview { round: u8, instructions: String },
    /// Cancel the running syna iteration (fire and forget).
    SynaCancel { review_id: String },
    /// Archive the run's syna review (fire and forget).
    SynaArchive { review_id: String },
}

impl Effect {
    /// Effects that drive agents; these are held back while a run is paused.
    pub fn drives_agents(&self) -> bool {
        matches!(
            self,
            Effect::SpawnPane { .. }
                | Effect::SendPrompt { .. }
                | Effect::AnswerDialog { .. }
                | Effect::SynaReview { .. }
        )
    }
}

/// Split effects into (run now, hold until resume) for a paused run.
pub fn split_paused(run: &Run, ev: &Event, effects: Vec<Effect>) -> (Vec<Effect>, Vec<Effect>) {
    if !run.paused || ev.bypasses_pause() {
        return (effects, vec![]);
    }
    effects.into_iter().partition(|e| !e.drives_agents())
}

const MIMIR: &str = "mimir";
const YOU: &str = "you";
const SYNA: &str = "syna";

/// The name a `mimir send` message is logged under: one line without control characters,
/// at most 40 chars; empty -> "external", and names mimir uses itself (you, mimir, syna,
/// the run's agents) get an "external:" prefix so a sender can't pose as them.
pub fn clean_sender(from: &str) -> String {
    let line = from.lines().next().unwrap_or("");
    let name: String = line
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string();
    let lower = name.to_lowercase();
    let reserved = ["you", "mimir", "syna", "orchestrator", "reviewer"].contains(&lower.as_str())
        || lower.starts_with("worker");
    if name.is_empty() {
        "external".into()
    } else if reserved {
        format!("external:{name}")
    } else {
        name
    }
}

/// Whether the run still takes `mimir send` messages (a Done run does until archived).
pub fn check_send(run: &Run) -> Result<(), String> {
    if run.archived {
        Err(format!(
            "run {} is archived: it no longer takes messages",
            run.short_id()
        ))
    } else if run.is_closed() {
        Err(format!(
            "run {} is {}: it no longer takes messages",
            run.short_id(),
            run.stage.label()
        ))
    } else {
        Ok(())
    }
}

/// Apply one event to a run.
pub fn step(run: &mut Run, ev: Event, cfg: &EngineCfg, now: u64) -> Vec<Effect> {
    let mut fx = Vec::new();
    if run.is_closed() {
        match ev {
            Event::Log { who, text } => run.log(who, text, now),
            // `check_report` accepts log lines from a finished run's agents.
            Event::Report {
                pane_id,
                report: Report::Log { text },
            } => {
                if let Some(who) = pane_name(run, &pane_id) {
                    run.log(who, text, now);
                }
            }
            // A Failed run can still be archived by hand.
            Event::Archive => archive(run, now, &mut fx),
            _ => {}
        }
        return fx;
    }
    // A landed (Done) run keeps its orchestrator until archived: it takes follow-ups,
    // messages and the orchestrator's reports, nothing else.
    if run.stage == Stage::Done
        && !matches!(
            ev,
            Event::Log { .. }
                | Event::Report { .. }
                | Event::FollowUp { .. }
                | Event::Archive
                | Event::PaneIdle { .. }
                | Event::SendToOrchestrator { .. }
                | Event::FlushInbox { .. }
        )
        && !matches!(&ev, Event::MessageAgent { pane_id, .. }
            if run.orchestrator_pane.as_deref() == Some(pane_id.as_str()))
    {
        return fx;
    }
    match ev {
        Event::Start => start(run, now, &mut fx),
        Event::Report { pane_id, report } => {
            if run.role_of(&pane_id).is_some() {
                drop_question(run, &pane_id);
            }
            on_report(run, &pane_id, report, cfg, now, &mut fx)
        }
        Event::PaneIdle {
            pane_id,
            last_message,
        } => {
            if run.orchestrator_pane.as_deref() == Some(pane_id.as_str()) {
                flush_inbox(run, now, &mut fx);
            }
            if !matches!(run.stage, Stage::Build | Stage::Review) {
                return fx;
            }
            let Some(w) = run.workers.iter_mut().find(|w| w.pane_id == pane_id) else {
                return fx;
            };
            if matches!(
                w.status,
                WorkerStatus::Starting | WorkerStatus::Working | WorkerStatus::Rework
            ) {
                w.status = WorkerStatus::Stalled;
                let name = w.name.clone();
                run.log(
                    MIMIR,
                    format!("{name} went idle without reporting done: needs you"),
                    now,
                );
            }
            let stalled = run
                .workers
                .iter()
                .any(|w| w.pane_id == pane_id && w.status == WorkerStatus::Stalled);
            let dialog_open = run
                .agent_question(&pane_id)
                .is_some_and(|q| q.kind == AskKind::Dialog);
            if let Some(text) = last_message.as_deref().map(message_tail)
                && stalled
                && !dialog_open
                && !text.is_empty()
            {
                drop_question(run, &pane_id);
                run.agent_questions.push(AgentQuestion {
                    pane_id,
                    kind: AskKind::Stopped,
                    text,
                    options: vec![],
                    at: now,
                });
            }
        }
        Event::AgentAsked {
            pane_id,
            kind,
            text,
            options,
        } => {
            let Some(name) = pane_name(run, &pane_id) else {
                return fx;
            };
            let line = match kind {
                AskKind::Permission => {
                    format!(
                        "{name} is waiting at a prompt in its pane: {}",
                        one_line(&text)
                    )
                }
                AskKind::Dialog | AskKind::Stopped => format!("{name} asks: {}", one_line(&text)),
            };
            if run
                .agent_question(&pane_id)
                .is_some_and(|q| q.kind == kind && q.text == text && q.options == options)
            {
                return fx;
            }
            drop_question(run, &pane_id);
            run.agent_questions.push(AgentQuestion {
                pane_id,
                kind,
                text,
                options,
                at: now,
            });
            run.log(MIMIR, line, now);
        }
        Event::AgentResumed { pane_id } => drop_question(run, &pane_id),
        Event::AnswerAgent { pane_id, text } => {
            let Some(name) = pane_name(run, &pane_id) else {
                run.log(
                    MIMIR,
                    "answer to a pane that is not part of this run ignored",
                    now,
                );
                return fx;
            };
            let kind = run.agent_question(&pane_id).map(|q| q.kind);
            if kind == Some(AskKind::Permission) {
                run.log(
                    MIMIR,
                    format!("{name} is waiting at a prompt: answer it in its pane"),
                    now,
                );
                return fx;
            }
            drop_question(run, &pane_id);
            if let Some(w) = run.workers.iter_mut().find(|w| w.pane_id == pane_id)
                && w.status == WorkerStatus::Stalled
            {
                w.status = WorkerStatus::Working;
            }
            run.log(YOU, format!("→ {name}: {}", one_line(&text)), now);
            fx.push(match kind {
                Some(AskKind::Dialog) => Effect::AnswerDialog { pane_id, text },
                Some(_) => Effect::SendPrompt {
                    pane_id,
                    text: format!("The user answered your question: {text}"),
                },
                None => Effect::SendPrompt { pane_id, text },
            });
        }
        Event::AnswerIntake { answers, mode } => answer_intake(run, answers, mode, now, &mut fx),
        Event::OverrideFinding { finding_id } => override_finding(run, &finding_id, now, &mut fx),
        Event::MessageAgent { pane_id, text } => {
            let Some(name) = pane_name(run, &pane_id) else {
                run.log(
                    MIMIR,
                    "message to a pane that is not part of this run ignored",
                    now,
                );
                return fx;
            };
            if run
                .agent_question(&pane_id)
                .is_some_and(|q| q.kind == AskKind::Stopped)
            {
                drop_question(run, &pane_id);
            }
            if let Some(w) = run.workers.iter_mut().find(|w| w.pane_id == pane_id)
                && w.status == WorkerStatus::Stalled
            {
                w.status = WorkerStatus::Working;
            }
            run.log(YOU, format!("→ {name}: {}", one_line(&text)), now);
            fx.push(Effect::SendPrompt { pane_id, text });
        }
        Event::SendToOrchestrator {
            from,
            text,
            orchestrator_busy,
        } => {
            let from = clean_sender(&from);
            let pane = run.orchestrator_pane.clone();
            match pane {
                Some(pane_id)
                    if !run.paused && run.stage != Stage::Queued && !orchestrator_busy =>
                {
                    run.log(
                        from.clone(),
                        format!("→ orchestrator: {}", one_line(&text)),
                        now,
                    );
                    // An idle orchestrator takes the whole backlog (oldest first) with it.
                    let mut msgs = std::mem::take(&mut run.inbox);
                    if !msgs.is_empty() {
                        run.log(
                            MIMIR,
                            format!(
                                "delivered {} waiting message(s) to the orchestrator",
                                msgs.len()
                            ),
                            now,
                        );
                    }
                    msgs.push(InboxMessage {
                        from,
                        text,
                        at: now,
                    });
                    fx.push(Effect::SendPrompt {
                        pane_id,
                        text: prompts::external_messages(&msgs),
                    });
                }
                _ => {
                    run.log(
                        from.clone(),
                        format!(
                            "→ orchestrator (waiting for its next turn): {}",
                            one_line(&text)
                        ),
                        now,
                    );
                    run.inbox.push(InboxMessage {
                        from,
                        text,
                        at: now,
                    });
                }
            }
        }
        Event::FlushInbox { orchestrator_busy } => {
            if !orchestrator_busy {
                flush_inbox(run, now, &mut fx);
            }
        }
        Event::FullReview => {
            if !matches!(run.stage, Stage::Build | Stage::Review | Stage::Gate)
                || run.workers.is_empty()
            {
                run.log(MIMIR, "full review: nothing to review yet", now);
                return fx;
            }
            run.log(YOU, "requested a full review", now);
            cancel_syna(run, &mut fx);
            run.blocker = None;
            run.reviewer_approved = false;
            run.checks.clear();
            run.diff_check = None;
            grant_budget(run, cfg, now);
            request_review(run, cfg, true, true, now, &mut fx);
        }
        Event::SetOptions {
            skip_review,
            approve_findings,
            target,
        } => set_options(
            run,
            skip_review,
            approve_findings,
            target,
            cfg,
            now,
            &mut fx,
        ),
        Event::ApproveFindings { skip } => approve_findings(run, &skip, cfg, now, &mut fx),
        Event::Pause => {
            if !run.paused {
                run.paused = true;
                run.log(YOU, "paused the run", now);
            }
        }
        Event::Resume => {
            if run.paused {
                run.paused = false;
                run.log(YOU, "resumed the run", now);
            }
        }
        Event::Abort => {
            run.log(YOU, "aborted the run", now);
            finish(run, Stage::Failed, now, &mut fx);
        }
        Event::Gate(action) => gate_action(run, action, cfg, now, &mut fx),
        Event::Escalation(action) => escalation(run, action, cfg, now, &mut fx),
        Event::FollowUp { accept } => follow_up(run, accept, cfg, now, &mut fx),
        Event::Archive => archive(run, now, &mut fx),
        Event::ChecksDone { checks } => {
            if run.stage != Stage::Gate {
                return fx;
            }
            for c in checks {
                match run.checks.iter_mut().find(|x| x.kind == c.kind) {
                    Some(x) => *x = c,
                    None => run.checks.push(c),
                }
            }
            let failed: Vec<&str> = run
                .checks
                .iter()
                .filter(|c| c.state == CheckState::Fail)
                .map(|c| c.kind.label())
                .collect();
            let text = if failed.is_empty() {
                "checks finished".to_string()
            } else {
                format!("checks finished; failing: {}", failed.join(", "))
            };
            run.log(MIMIR, text, now);
        }
        Event::PrCreated { url } => {
            let verb = if run.pr_url.is_some() {
                "PR updated"
            } else {
                "PR created"
            };
            let text = match &url {
                Some(u) => format!("{verb}: {u}"),
                None => format!("{verb} (dry run)"),
            };
            if url.is_some() {
                run.pr_url = url;
            }
            run.log(MIMIR, text, now);
            finish(run, Stage::Done, now, &mut fx);
            landed(run, &mut fx);
        }
        Event::PrFailed { error } => {
            run.blocker = Some(Blocker::Gate);
            run.log(MIMIR, format!("creating the PR failed: {error}"), now);
        }
        Event::Merged { into, commit } => {
            let text = match &commit {
                Some(c) => format!("merged into {into} ({c})"),
                None => format!("merged into {into} (dry run)"),
            };
            run.merged_into = Some(into);
            run.log(MIMIR, text, now);
            finish(run, Stage::Done, now, &mut fx);
            landed(run, &mut fx);
        }
        Event::MergeFailed { error } => merge_failed(run, &error, now),
        Event::BaseMoved => base_moved(run, now, &mut fx),
        Event::Failed { error, fatal } => {
            run.log(MIMIR, error, now);
            if fatal {
                finish(run, Stage::Failed, now, &mut fx);
            } else {
                run.blocker = Some(Blocker::Escalation);
                // A review round waiting on the diff hash (`diff_check`) stays pending:
                // `diff_hashed` ignores the reply while escalated, and an extra round
                // requests it again with the same flags.
            }
        }
        Event::Log { who, text } => run.log(who, text, now),
        Event::SynaSubmitted {
            round,
            review_id,
            iteration,
        } => {
            if run.reviewer != RunReviewer::Syna {
                return fx;
            }
            // Keep the review id even for a stale round: the run has that review.
            run.syna.review_id = Some(review_id);
            if syna_round_live(run, round) && run.syna.iteration != Some(iteration) {
                run.syna.iteration = Some(iteration);
                run.syna.status = format!("iteration {iteration} queued");
                run.log(
                    SYNA,
                    format!(
                        "reviewing round {} (iteration {iteration})",
                        run.shown_round()
                    ),
                    now,
                );
            }
        }
        Event::SynaProgress { line } => {
            let round = run.syna.round;
            if !syna_round_live(run, round) || line.trim().is_empty() {
                return fx;
            }
            // Only the latest line, shown on the run screen: syna emits one per tool call,
            // far too many for the persisted activity log.
            run.syna.status = line.trim().to_string();
            run.reviewer_activity.record(line.trim().to_string(), now);
        }
        Event::SynaDone {
            round,
            verdict,
            findings,
        } => {
            if !syna_round_live(run, round) {
                return fx;
            }
            run.syna.status = format!("done: {verdict}");
            run.log(SYNA, format!("verdict {verdict}"), now);
            reviewer_findings(run, SYNA.into(), findings, cfg, now, &mut fx);
        }
        Event::SynaFailed { round, error } => {
            if !syna_round_live(run, round) {
                return fx;
            }
            run.log(
                MIMIR,
                format!("syna review failed: {error}: needs you"),
                now,
            );
            run.syna.status = "failed".into();
            run.syna.error = Some(error);
            run.blocker = Some(Blocker::Escalation);
        }
        Event::DiffHashed { hash } => diff_hashed(run, hash, cfg, now, &mut fx),
    }
    // A killed pane no longer waits on anything; a finished run asks nothing.
    if run.stage.is_finished() {
        run.agent_questions.clear();
    } else {
        for e in &fx {
            if let Effect::KillPane { pane_id } | Effect::RetirePane { pane_id } = e {
                drop_question(run, pane_id);
            }
        }
    }
    fx
}

/// Tell the orchestrator (kept alive) that the run landed and takes follow-ups.
fn landed(run: &Run, fx: &mut Vec<Effect>) {
    if let Some(o) = &run.orchestrator_pane {
        fx.push(Effect::SendPrompt {
            pane_id: o.clone(),
            text: prompts::landed(run),
        });
    }
}

/// The user archived a finished run: stop every pane left, archive its session, hide it.
fn archive(run: &mut Run, now: u64, fx: &mut Vec<Effect>) {
    if !run.stage.is_finished() || run.archived {
        let text = if run.archived {
            "the run is already archived"
        } else {
            "only a finished run can be archived; discard it instead"
        };
        run.log(MIMIR, text, now);
        return;
    }
    // Failed/Discarded runs stopped their panes when they ended.
    if run.stage == Stage::Done {
        if let Some(p) = &run.orchestrator_pane {
            fx.push(Effect::KillPane { pane_id: p.clone() });
        }
        for w in run.workers.iter_mut() {
            if w.status != WorkerStatus::Stopped {
                fx.push(Effect::KillPane {
                    pane_id: w.pane_id.clone(),
                });
            }
            w.status = WorkerStatus::Stopped;
        }
    }
    run.pending_plan = None;
    drop_inbox(run, "the run was archived", now);
    run.archived = true;
    run.log(YOU, "archived the run", now);
    fx.push(Effect::Archive);
}

/// Forget the waiting `mimir send` messages (with a log line saying why).
fn drop_inbox(run: &mut Run, why: &str, now: u64) {
    if !run.inbox.is_empty() {
        let n = run.inbox.len();
        run.inbox.clear();
        run.log(MIMIR, format!("{n} waiting message(s) dropped: {why}"), now);
    }
}

/// Forget the question of a pane (if any).
fn drop_question(run: &mut Run, pane_id: &str) {
    run.agent_questions.retain(|q| q.pane_id != pane_id);
}

/// Longest agent message kept as a `Stopped` question (chars).
const MESSAGE_TAIL: usize = 800;

/// The end of an agent's last message: trimmed, and if long, the last ~800 chars cut at
/// a paragraph or line boundary and prefixed with "…".
fn message_tail(msg: &str) -> String {
    let msg = msg.trim();
    let n = msg.chars().count();
    if n <= MESSAGE_TAIL {
        return msg.to_string();
    }
    let start = msg
        .char_indices()
        .nth(n - MESSAGE_TAIL)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let tail = &msg[start..];
    let cut = tail
        .find("\n\n")
        .map(|i| i + 2)
        .or_else(|| tail.find('\n').map(|i| i + 1))
        .filter(|&i| !tail[i..].trim().is_empty())
        .unwrap_or(0);
    format!("…{}", tail[cut..].trim())
}

fn one_line(s: &str) -> String {
    let first = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let more = s.trim().lines().count() > 1;
    let mut out: String = first.chars().take(120).collect();
    if more || first.chars().count() > 120 {
        out.push('…');
    }
    out
}

/// Display name of a run pane ("orchestrator", "worker-2", "reviewer").
fn pane_name(run: &Run, pane_id: &str) -> Option<String> {
    run.role_of(pane_id).map(|(role, w)| match w {
        Some(w) => w.name.clone(),
        None => role.label().to_string(),
    })
}

/// Type the waiting `mimir send` messages into the orchestrator (not while paused).
fn flush_inbox(run: &mut Run, now: u64, fx: &mut Vec<Effect>) {
    if run.inbox.is_empty() || run.paused {
        return;
    }
    let Some(pane_id) = run.orchestrator_pane.clone() else {
        return;
    };
    let text = prompts::external_messages(&run.inbox);
    let n = run.inbox.len();
    run.inbox.clear();
    run.log(
        MIMIR,
        format!("delivered {n} waiting message(s) to the orchestrator"),
        now,
    );
    fx.push(Effect::SendPrompt { pane_id, text });
}

fn start(run: &mut Run, now: u64, fx: &mut Vec<Effect>) {
    if run.stage != Stage::Queued {
        return;
    }
    run.set_stage(Stage::Intake, now);
    let pane_id = new_id();
    run.orchestrator_pane = Some(pane_id.clone());
    run.log(MIMIR, "started; orchestrator is gathering context", now);
    let mut prompt = prompts::orchestrator_initial(run);
    if !run.inbox.is_empty() {
        prompt.push_str("\n\n");
        prompt.push_str(&prompts::external_messages(&run.inbox));
        let n = run.inbox.len();
        run.inbox.clear();
        run.log(
            MIMIR,
            format!("delivered {n} waiting message(s) to the orchestrator"),
            now,
        );
    }
    fx.push(Effect::CreateSession);
    fx.push(Effect::SpawnPane {
        pane_id,
        role: Role::Orchestrator,
        name: Role::Orchestrator.label().into(),
        prompt,
    });
}

fn on_report(
    run: &mut Run,
    pane_id: &str,
    report: Report,
    cfg: &EngineCfg,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    if let Err(msg) = check_report(run, pane_id, &report) {
        run.log(MIMIR, msg, now);
        return;
    }
    let Some((role, worker_id)) = run
        .role_of(pane_id)
        .map(|(r, w)| (r, w.map(|w| w.id.clone())))
    else {
        return;
    };
    let who = pane_name(run, pane_id).unwrap_or_else(|| role.label().into());
    match (role, report) {
        (_, Report::Log { text }) => run.log(who, text, now),

        (
            Role::Orchestrator,
            Report::Context {
                title,
                figured_out,
                invariants,
            },
        ) => {
            if let Some(t) = title
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
            {
                run.title = t;
            }
            let n = figured_out.len();
            for f in figured_out {
                if !f.trim().is_empty() && !run.figured_out.contains(&f) {
                    run.figured_out.push(f);
                }
            }
            let mut ni = 0;
            for i in invariants {
                let i = i.trim().to_string();
                if !i.is_empty() && !run.invariants.contains(&i) {
                    run.invariants.push(i);
                    ni += 1;
                }
            }
            let inv = if ni > 0 {
                format!(", {ni} invariant(s)")
            } else {
                String::new()
            };
            run.log(
                who,
                format!("figured out {n} thing(s) about the request{inv}"),
                now,
            );
            if run.stage == Stage::Intake
                && run.blocker.is_none()
                && run.open_questions().next().is_none()
            {
                run.set_stage(Stage::Plan, now);
            }
        }
        (Role::Orchestrator, Report::Ask { questions }) => {
            let questions: Vec<_> = questions
                .into_iter()
                .filter(|q| !q.text.trim().is_empty())
                .collect();
            if questions.is_empty() {
                return;
            }
            let n = questions.len();
            for q in questions {
                let id = format!("q{}", run.questions.len() + 1);
                run.questions.push(Question {
                    id,
                    text: q.text,
                    options: q.options,
                    answer: None,
                });
            }
            run.set_stage(Stage::Intake, now);
            run.blocker = Some(Blocker::Questions);
            run.log(who, format!("asked {n} question(s): needs you"), now);
        }
        (Role::Orchestrator, Report::Plan { tasks }) => {
            if !matches!(run.stage, Stage::Intake | Stage::Plan) {
                // check_report only lets a non-empty follow-up plan through here.
                let n = tasks.len();
                run.pending_plan = Some(PendingPlan { tasks, at: now });
                run.log(
                    who,
                    format!("proposed a follow-up round: {n} task(s): needs you"),
                    now,
                );
                return;
            }
            if tasks.is_empty() {
                run.blocker = Some(Blocker::Escalation);
                run.log(who, "sent an empty plan: needs you", now);
                return;
            }
            run.blocker = None;
            start_build(run, tasks, cfg, now, fx);
        }
        (Role::Orchestrator, Report::PrDraft { title, body }) => {
            run.pr_draft = PrDraft { title, body };
            run.log(who, "wrote the PR draft", now);
        }

        (Role::Worker, Report::Progress { pct, note }) => {
            let id = worker_id.unwrap_or_default();
            let task_ids = {
                let w = run.worker_mut(&id).unwrap();
                w.status = if w.status == WorkerStatus::Rework {
                    WorkerStatus::Rework
                } else {
                    WorkerStatus::Working
                };
                w.finished_at = None;
                w.progress = pct.min(100);
                w.note = note.clone();
                w.task_ids.clone()
            };
            for t in run.tasks.iter_mut().filter(|t| task_ids.contains(&t.id)) {
                if t.status == TaskStatus::Pending {
                    t.status = TaskStatus::InProgress;
                }
            }
            run.log(who, format!("{}% {}", pct.min(100), note), now);
            fx.push(Effect::RefreshDiff);
        }
        (Role::Worker, Report::Done { summary }) => {
            let id = worker_id.unwrap_or_default();
            let task_ids = {
                let w = run.worker_mut(&id).unwrap();
                w.status = WorkerStatus::Done;
                w.finished_at = Some(now);
                w.progress = 100;
                w.note = summary.clone();
                w.task_ids.clone()
            };
            for t in run.tasks.iter_mut().filter(|t| task_ids.contains(&t.id)) {
                t.status = TaskStatus::Done;
            }
            run.log(who, format!("done: {}", one_line(&summary)), now);
            fx.push(Effect::RefreshDiff);
            // Workers stopped in an earlier round (gate, follow-up) count as finished.
            if run.stage == Stage::Build
                && run
                    .workers
                    .iter()
                    .all(|w| matches!(w.status, WorkerStatus::Done | WorkerStatus::Stopped))
                && run.workers.iter().any(|w| w.status == WorkerStatus::Done)
            {
                // With review off no automatic round starts; explicit requests (FullReview,
                // an extra round) still run one.
                if run.skip_review {
                    let text = if run.review_round == 0 {
                        "workers done; review skipped"
                    } else {
                        "workers done; review off"
                    };
                    run.log(MIMIR, text, now);
                    enter_gate(run, now, fx);
                } else {
                    request_review(run, cfg, false, false, now, fx);
                }
            }
        }

        (Role::Reviewer, Report::Findings { items }) => {
            reviewer_findings(run, who, items, cfg, now, fx)
        }
        (Role::Reviewer, Report::Approve { note }) => {
            let text = match note.filter(|n| !n.trim().is_empty()) {
                Some(n) => format!("approved round {}: {}", run.shown_round(), one_line(&n)),
                None => format!("approved round {}", run.shown_round()),
            };
            run.log(who, text, now);
            run.reviewer_approved = true;
            record_verdict(run, now);
            enter_gate(run, now, fx);
        }

        (Role::Orchestrator, Report::MergeReady { note }) => {
            let text = match note.filter(|n| !n.trim().is_empty()) {
                Some(n) => format!(
                    "merged {} into the branch: {}",
                    base_name(run),
                    one_line(&n)
                ),
                None => format!("merged {} into the branch", base_name(run)),
            };
            run.log(who, text, now);
            fx.push(Effect::MergeLocal {
                title: run.pr_draft.title.clone(),
                body: run.pr_draft.body.clone(),
            });
        }
        (Role::Orchestrator, Report::MergeFailed { reason }) => {
            run.log(
                who,
                format!(
                    "could not merge {} in: {}",
                    base_name(run),
                    one_line(&reason)
                ),
                now,
            );
            merge_failed(run, &reason, now);
        }

        // Everything else was rejected by `check_report`.
        _ => {}
    }
}

/// A verdict the engine accepted for the current round: the run acts on it (gate, rework
/// or escalation), so the activity records it and ends, whether or not the reviewer pane
/// could be armed (agy never is).
fn record_verdict(run: &mut Run, now: u64) {
    run.reviewer_activity.verdict = true;
    run.reviewer_activity.finish(now);
}

/// A review round's findings (from the reviewer pane or syna): record and route them,
/// then rework, escalate or go to the gate.
fn reviewer_findings(
    run: &mut Run,
    who: String,
    items: Vec<ReportFinding>,
    cfg: &EngineCfg,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    record_verdict(run, now);
    let round = run.review_round;
    if !run.sent_tracked {
        // Saved before `sent` was tracked: earlier rounds' routed findings were sent by
        // their rework rounds.
        for f in run
            .findings
            .iter_mut()
            .filter(|f| f.round < round && !f.overridden && f.worker.is_some())
        {
            f.sent = true;
        }
        run.sent_tracked = true;
    }
    for item in items {
        let worker = route_finding(run, &item);
        let id = format!("f{}", run.findings.len() + 1);
        let file = item.file.map(|f| normalize_path(&f));
        let key = finding_key(item.severity, file.as_deref(), item.line, &item.text);
        // Already sent to a worker (or overridden, e.g. skipped at approval) in an earlier
        // round with the same file/line/text: carry it as unresolved (or overridden)
        // instead of sending it again.
        let root = run
            .findings
            .iter()
            .find(|f| {
                f.round < round
                    && (f.sent || f.repeat_of.is_some() || f.overridden)
                    && finding_key(f.severity, f.file.as_deref(), f.line, &f.text) == key
            })
            .map(|f| f.repeat_of.clone().unwrap_or_else(|| f.id.clone()));
        let overridden = root
            .as_deref()
            .and_then(|r| run.findings.iter().find(|f| f.id == r))
            .is_some_and(|f| f.overridden);
        let level = finding_level(item.severity, item.level.as_deref());
        let muted = !cfg
            .act_on
            .iter()
            .any(|l| l.trim().eq_ignore_ascii_case(level));
        run.findings.push(Finding {
            id,
            severity: item.severity,
            worker,
            file,
            line: item.line,
            text: item.text,
            round,
            overridden,
            sent: false,
            repeat_of: root,
            level: item.level,
            muted,
        });
    }
    let blocking = run.blocking_findings().count();
    let repeats = run
        .blocking_findings()
        .filter(|f| f.round == round && f.unresolved())
        .count();
    let nits = run
        .findings
        .iter()
        .filter(|f| f.round == round && f.severity == Severity::Nit && !f.muted)
        .count();
    let muted = run
        .findings
        .iter()
        .filter(|f| f.round == round && f.muted)
        .count();
    let shown = run.shown_round();
    let mut text = if repeats > 0 {
        format!("round {shown}: {blocking} blocking ({repeats} unresolved repeats), {nits} nit(s)")
    } else {
        format!("round {shown}: {blocking} blocking, {nits} nit(s)")
    };
    if muted > 0 {
        text.push_str(&format!(", {muted} muted"));
    }
    run.log(who, text, now);
    after_findings(run, cfg, now, fx);
}

/// syna is reviewing `round` right now and its results count: the run is in Review with
/// syna as its reviewer, on that round, and the round has not failed or been handed to the
/// built-in reviewer.
fn syna_round_live(run: &Run, round: u8) -> bool {
    run.stage == Stage::Review
        && run.diff_check.is_none()
        && run.blocker != Some(Blocker::Findings)
        && run.reviewer == RunReviewer::Syna
        && round == run.review_round
        && run.syna.round == round
        && run.syna.error.is_none()
}

/// Cancel the syna iteration in flight, if any (a new round or the build supersedes it).
fn cancel_syna(run: &Run, fx: &mut Vec<Effect>) {
    if syna_round_live(run, run.review_round)
        && let Some(id) = &run.syna.review_id
    {
        fx.push(Effect::SynaCancel {
            review_id: id.clone(),
        });
    }
}

/// The `mimir report` kind name of a report ("plan", "merge-ready", …).
pub fn report_kind(report: &Report) -> &'static str {
    match report {
        Report::Context { .. } => "context",
        Report::Ask { .. } => "ask",
        Report::Plan { .. } => "plan",
        Report::PrDraft { .. } => "pr-draft",
        Report::Progress { .. } => "progress",
        Report::Done { .. } => "done",
        Report::Findings { .. } => "findings",
        Report::Approve { .. } => "approve",
        Report::MergeReady { .. } => "merge-ready",
        Report::MergeFailed { .. } => "merge-failed",
        Report::Log { .. } => "log",
    }
}

/// "is in Review", "is at the gate", "is Done" … for messages about a run's stage.
fn stage_phrase(run: &Run) -> String {
    match run.stage {
        Stage::Gate => "is at the gate".into(),
        Stage::Done => "is Done".into(),
        Stage::Failed => "has failed".into(),
        Stage::Discarded => "was discarded".into(),
        s => format!("is in {}", s.label()),
    }
}

/// Whether the run accepts this report from this pane right now. `Ok(msg)`: accepted, `msg`
/// is the one-line confirmation for the reporting agent. `Err(msg)`: rejected; `msg` names
/// the run, its stage, why, and what to do instead. `on_report` and the daemon (which makes
/// `mimir report` fail with it) share this check.
pub fn check_report(run: &Run, pane_id: &str, report: &Report) -> Result<String, String> {
    let id = run.short_id();
    let kind = report_kind(report);
    let Some((role, worker)) = run.role_of(pane_id) else {
        return Err(format!(
            "this pane is not an agent of run {id}: its `{kind}` report was not accepted"
        ));
    };
    if let Report::Log { .. } = report {
        return Ok("reported".into());
    }
    let phrase = stage_phrase(run);
    if run.is_closed() {
        let phrase = if run.archived {
            "is archived".to_string()
        } else {
            phrase
        };
        return Err(format!(
            "run {id} {phrase}: it no longer accepts reports; ask the user to start a new run"
        ));
    }
    if run.stage == Stage::Done {
        return match report {
            Report::PrDraft { .. } if role == Role::Orchestrator => Ok("reported".into()),
            Report::Plan { tasks } if role == Role::Orchestrator && !tasks.is_empty() => {
                Ok(format!(
                    "follow-up plan with {} task(s) sent; run {id} waits for the user to \
                     confirm it in mimir",
                    tasks.len()
                ))
            }
            Report::Plan { .. } if role == Role::Orchestrator => Err(format!(
                "run {id} is Done: a follow-up plan needs at least one task"
            )),
            _ => Err(format!(
                "run {id} is Done: only a follow-up plan from the orchestrator (`mimir report \
                 plan --json -`) is accepted now, not `{kind}` reports"
            )),
        };
    }
    let name = worker
        .map(|w| w.name.clone())
        .unwrap_or_else(|| role.label().to_string());
    let owner = match report {
        Report::Progress { .. } | Report::Done { .. } => Role::Worker,
        Report::Findings { .. } | Report::Approve { .. } => Role::Reviewer,
        _ => Role::Orchestrator,
    };
    if owner != role {
        let only = match owner {
            Role::Orchestrator => "the orchestrator sends",
            Role::Worker => "workers send",
            Role::Reviewer => "the reviewer sends",
        };
        return Err(format!(
            "only {only} `{kind}` reports (you are the {name} of run {id})"
        ));
    }
    let planning = matches!(run.stage, Stage::Intake | Stage::Plan);
    let ok = || Ok("reported".to_string());
    match report {
        Report::Context { .. } | Report::PrDraft { .. } | Report::Log { .. } => ok(),
        Report::Ask { .. } if planning => ok(),
        Report::Ask { .. } => Err(format!(
            "run {id} {phrase}: ask reports are only accepted while planning; ask the user in \
             your pane instead"
        )),
        Report::Plan { .. } if planning => ok(),
        Report::Plan { tasks } => {
            if !matches!(run.stage, Stage::Build | Stage::Review | Stage::Gate) {
                return Err(format!(
                    "run {id} {phrase}: plan reports are only accepted while planning or, as a \
                     follow-up round, after the build started"
                ));
            }
            if let Some(what) = landing(run) {
                return Err(format!(
                    "run {id} {phrase} and {what}: a follow-up plan can't be accepted now; tell \
                     the user, and send it again if that fails (a finished run takes no more \
                     plans)"
                ));
            }
            if tasks.is_empty() {
                return Err(format!(
                    "run {id} {phrase}: a follow-up plan needs at least one task"
                ));
            }
            Ok(format!(
                "follow-up plan with {} task(s) sent; run {id} waits for the user to confirm it \
                 in mimir",
                tasks.len()
            ))
        }
        Report::MergeReady { .. } | Report::MergeFailed { .. } if merging(run) => ok(),
        Report::MergeReady { .. } | Report::MergeFailed { .. } => Err(format!(
            "run {id} {phrase} and is not being merged: `{kind}` reports are only accepted \
             while mimir asks you to merge the base branch in"
        )),
        Report::Progress { .. } | Report::Done { .. } => {
            if worker.is_some_and(|w| w.status == WorkerStatus::Stopped) {
                return Err(format!(
                    "{name} was stopped: run {id} {phrase} and no longer takes `{kind}` reports \
                     from it; stop and wait for instructions"
                ));
            }
            if matches!(run.stage, Stage::Build | Stage::Review) {
                ok()
            } else {
                Err(format!(
                    "run {id} {phrase}: `{kind}` reports are only accepted while building"
                ))
            }
        }
        Report::Findings { .. } | Report::Approve { .. }
            if run.blocker == Some(Blocker::Findings) =>
        {
            Err(format!(
                "run {id} {phrase}: this round's findings were already reported and wait for \
                 the user to choose which to act on; wait for the next round's instructions"
            ))
        }
        Report::Findings { .. } | Report::Approve { .. }
            if run.stage == Stage::Review && run.diff_check.is_none() =>
        {
            ok()
        }
        Report::Findings { .. } | Report::Approve { .. } => Err(format!(
            "run {id} {phrase}: `{kind}` reports are only accepted during a review round; wait \
             for the next round's instructions"
        )),
    }
}

/// Number of the highest `<prefix><n>` id or name in `ids` (0 if none).
fn max_num<'a>(ids: impl Iterator<Item = &'a str>, prefix: &str) -> usize {
    ids.filter_map(|s| s.strip_prefix(prefix)?.parse::<usize>().ok())
        .max()
        .unwrap_or(0)
}

/// Workers that got tasks from a plan, in slot order.
struct Assigned {
    /// Indices into `run.workers` of the workers that got tasks (reused or new).
    slots: Vec<usize>,
    /// The subset of `slots` that are earlier workers handed new tasks.
    reused: Vec<usize>,
    /// Number of task groups in the plan.
    groups: usize,
}

/// Append tasks for `planned` to the run and hand them to workers: tasks grouped by their
/// planned `worker` number (tasks without one get their own group), at most
/// `cfg.free_slots` workers (at least one). Each group goes to a finished (Done/Stopped)
/// earlier worker when there is one: `worker-k` for planned number k, else the lowest
/// free finished one; otherwise a new worker is appended, numbered after the highest
/// existing one. Workers still on the current round are never reused. A reused worker
/// keeps its id, pane and earlier tasks and is reset to Starting. Task ids continue after
/// the highest existing `t<n>`.
fn add_workers(run: &mut Run, planned: &[PlannedTask], cfg: &EngineCfg, now: u64) -> Assigned {
    let mut groups: Vec<(Option<u8>, Vec<usize>)> = vec![];
    for (i, t) in planned.iter().enumerate() {
        match t
            .worker
            .and_then(|k| groups.iter_mut().find(|g| g.0 == Some(k)))
        {
            Some(g) => g.1.push(i),
            None => groups.push((t.worker, vec![i])),
        }
    }
    let n = groups.len().min(cfg.free_slots).max(1);
    let t0 = max_num(run.tasks.iter().map(|t| t.id.as_str()), "t");
    let k0 = max_num(run.workers.iter().map(|w| w.id.as_str()), "w").max(max_num(
        run.workers.iter().map(|w| w.name.as_str()),
        "worker-",
    ));
    let finished = |w: &Worker| matches!(w.status, WorkerStatus::Done | WorkerStatus::Stopped);
    // Pick a worker for each of the first n groups: a matching number first, then the
    // lowest free finished worker, else a new one.
    let mut slots: Vec<Option<usize>> = vec![None; n];
    for (slot, (num, _)) in slots.iter_mut().zip(&groups) {
        let name = num.map(|k| format!("worker-{k}"));
        *slot = run
            .workers
            .iter()
            .position(|w| finished(w) && name.as_deref() == Some(w.name.as_str()));
    }
    for gi in 0..n {
        if slots[gi].is_some() {
            continue;
        }
        slots[gi] = (0..run.workers.len())
            .find(|i| finished(&run.workers[*i]) && !slots.contains(&Some(*i)));
    }
    let mut reused = vec![];
    let mut next = k0;
    let slots: Vec<usize> = slots
        .into_iter()
        .map(|s| match s {
            Some(i) => {
                let w = &mut run.workers[i];
                w.status = WorkerStatus::Starting;
                w.progress = 0;
                w.note.clear();
                w.doing.clear();
                w.doing_at = 0;
                w.last_file.clear();
                w.started_at = now;
                w.finished_at = None;
                reused.push(i);
                i
            }
            None => {
                next += 1;
                run.workers.push(Worker {
                    id: format!("w{next}"),
                    name: format!("worker-{next}"),
                    pane_id: new_id(),
                    task_ids: vec![],
                    status: WorkerStatus::Starting,
                    progress: 0,
                    note: String::new(),
                    files_touched: vec![],
                    diff: (0, 0),
                    model: None,
                    effort: None,
                    doing: String::new(),
                    doing_at: 0,
                    started_at: now,
                    finished_at: None,
                    last_file: String::new(),
                });
                run.workers.len() - 1
            }
        })
        .collect();
    for (gi, (_, idxs)) in groups.iter().enumerate() {
        let w = slots[gi % n];
        for &i in idxs {
            let t = &planned[i];
            let id = format!("t{}", t0 + i + 1);
            run.workers[w].task_ids.push(id.clone());
            run.tasks.push(Task {
                id,
                title: t.title.clone(),
                detail: t.detail.clone(),
                files: t.files.iter().map(|f| normalize_path(f)).collect(),
                worker: Some(run.workers[w].id.clone()),
                status: TaskStatus::Pending,
            });
        }
    }
    run.tasks
        .sort_by_key(|t| t.id.trim_start_matches('t').parse::<usize>().unwrap_or(0));
    // Each worker runs the strongest model picked for any of its new tasks (earlier tasks
    // map outside `planned` and are skipped).
    for &wi in &slots {
        let w = &mut run.workers[wi];
        let picked = w.task_ids.iter().filter_map(|id| {
            let i: usize = id.trim_start_matches('t').parse().ok()?;
            planned.get(i.checked_sub(t0 + 1)?)?.model.as_deref()
        });
        w.model = strongest_model(picked).map(str::to_string);
        let picked = w.task_ids.iter().filter_map(|id| {
            let i: usize = id.trim_start_matches('t').parse().ok()?;
            planned.get(i.checked_sub(t0 + 1)?)?.effort.as_deref()
        });
        w.effort = highest_effort(picked).map(str::to_string);
    }
    Assigned {
        slots,
        reused,
        groups: groups.len(),
    }
}

/// Log line for the workers that got tasks: "<n> task(s) on <k> worker(s) (models);
/// overflow note".
fn workers_text(run: &Run, a: &Assigned, tasks: usize, cfg: &EngineCfg) -> String {
    let n = a.slots.len();
    let mut text = format!("{tasks} task(s) on {n} worker(s)");
    let models: Vec<String> = a
        .slots
        .iter()
        .map(|&i| &run.workers[i])
        .filter_map(|w| {
            let tag = [w.model.as_deref(), w.effort.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            (!tag.is_empty()).then(|| format!("{} {tag}", w.name))
        })
        .collect();
    if !models.is_empty() {
        text.push_str(&format!(" ({})", models.join(", ")));
    }
    if !a.reused.is_empty() {
        let names: Vec<&str> = a
            .reused
            .iter()
            .map(|&i| run.workers[i].name.as_str())
            .collect();
        text.push_str(&format!("; reusing {}", names.join(", ")));
    }
    if a.groups > n {
        text.push_str(&format!(
            "; {} task group(s) queued onto existing workers ({} free slot(s))",
            a.groups - n,
            cfg.free_slots
        ));
    }
    text
}

/// Create tasks and workers from the plan and spawn the worker panes.
fn start_build(
    run: &mut Run,
    planned: Vec<PlannedTask>,
    cfg: &EngineCfg,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    run.tasks.clear();
    run.workers.clear();
    let assigned = add_workers(run, &planned, cfg, now);
    run.set_stage(Stage::Build, now);
    let text = format!("plan: {}", workers_text(run, &assigned, planned.len(), cfg));
    run.log("orchestrator", text, now);
    for w in &run.workers {
        fx.push(Effect::SpawnPane {
            pane_id: w.pane_id.clone(),
            role: Role::Worker,
            name: w.name.clone(),
            prompt: prompts::worker_initial(run, w),
        });
    }
}

/// The user confirmed or declined the orchestrator's follow-up plan.
fn follow_up(run: &mut Run, accept: bool, cfg: &EngineCfg, now: u64, fx: &mut Vec<Effect>) {
    if run.pending_plan.is_none() {
        run.log(MIMIR, "no follow-up plan to confirm", now);
        return;
    }
    if !matches!(
        run.stage,
        Stage::Build | Stage::Review | Stage::Gate | Stage::Done
    ) || landing(run).is_some()
    {
        let why = if let Some(what) = landing(run) {
            what
        } else {
            format!("run {} {}", run.short_id(), stage_phrase(run))
        };
        run.log(
            MIMIR,
            format!("the follow-up plan can't start now: {why}"),
            now,
        );
        return;
    }
    let Some(plan) = run.pending_plan.take() else {
        return;
    };
    let orchestrator = run.orchestrator_pane.clone();
    if !accept {
        run.log(YOU, "declined the follow-up plan", now);
        if let Some(o) = orchestrator {
            fx.push(Effect::SendPrompt {
                pane_id: o,
                text: prompts::follow_up_declined(),
            });
        }
        return;
    }
    // Finished workers take the new tasks first (add_workers); the ones still working on
    // the current round keep going alongside them.
    let assigned = add_workers(run, &plan.tasks, cfg, now);
    // Finished workers that got nothing new are done for good.
    for w in run
        .workers
        .iter_mut()
        .filter(|w| w.status == WorkerStatus::Done)
    {
        fx.push(Effect::KillPane {
            pane_id: w.pane_id.clone(),
        });
        w.status = WorkerStatus::Stopped;
    }
    // A review in progress is moot: the next round reviews the new work too.
    if run.stage == Stage::Review
        && let Some(p) = &run.reviewer_pane
    {
        fx.push(Effect::KillPane { pane_id: p.clone() });
    }
    cancel_syna(run, fx);
    if matches!(run.stage, Stage::Gate | Stage::Done) {
        // The PR description has to cover the new work: ask for a fresh one at the gate.
        run.pr_draft = PrDraft::default();
    }
    if run.stage == Stage::Done {
        // Landing again: `pr_url` is kept so the next landing updates the same PR.
        run.merged_into = None;
        run.merge_handoffs = 0;
        // The landed run's syna review was archived: the next round starts a new one.
        if run.syna.review_id.is_some() {
            run.syna = Default::default();
        }
    }
    run.blocker = None;
    run.reviewer_approved = false;
    run.checks.clear();
    run.round_base = run.review_round;
    clear_halt(run);
    run.set_stage(Stage::Build, now);
    let text = workers_text(run, &assigned, plan.tasks.len(), cfg);
    run.log(YOU, "confirmed the follow-up plan", now);
    run.log(MIMIR, format!("follow-up round: {text}"), now);
    for &i in &assigned.slots {
        let w = &run.workers[i];
        if assigned.reused.contains(&i) {
            // Typed into the live pane, or resumes the stopped one with this as its first
            // prompt (picking up `w.model`). A live pane keeps its current model until it
            // is restarted.
            fx.push(Effect::SendPrompt {
                pane_id: w.pane_id.clone(),
                text: prompts::worker_reassigned(run, w),
            });
        } else {
            fx.push(Effect::SpawnPane {
                pane_id: w.pane_id.clone(),
                role: Role::Worker,
                name: w.name.clone(),
                prompt: prompts::worker_follow_up(run, w),
            });
        }
    }
    if let Some(o) = orchestrator {
        let names: Vec<String> = assigned
            .slots
            .iter()
            .map(|&i| run.workers[i].name.clone())
            .collect();
        fx.push(Effect::SendPrompt {
            pane_id: o,
            text: prompts::follow_up_started(plan.tasks.len(), &names),
        });
    }
}

fn normalize_path(p: &str) -> String {
    p.trim().trim_start_matches("./").to_string()
}

/// What makes two findings "the same": severity, file, line and text (whitespace
/// collapsed). A nit raised again as blocking is a new finding.
fn finding_key(
    severity: Severity,
    file: Option<&str>,
    line: Option<u32>,
    text: &str,
) -> (Severity, Option<String>, Option<u32>, String) {
    (
        severity,
        file.map(normalize_path),
        line,
        text.split_whitespace().collect::<Vec<_>>().join(" "),
    )
}

/// Route a finding: by worker name/number, else by file, else the first worker.
fn route_finding(run: &Run, f: &ReportFinding) -> Option<Id> {
    if let Some(w) = f.worker.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let lower = w.to_ascii_lowercase();
        let num = lower
            .trim_start_matches("worker")
            .trim_start_matches(['-', '_', ' ', '#'])
            .trim_start_matches('w')
            .parse::<usize>()
            .ok();
        let found = run
            .workers
            .iter()
            .find(|x| x.id == w || x.name.eq_ignore_ascii_case(w))
            .or_else(|| {
                num.and_then(|n| n.checked_sub(1))
                    .and_then(|i| run.workers.get(i))
            });
        if let Some(x) = found {
            return Some(x.id.clone());
        }
    }
    if let Some(file) = f
        .file
        .as_deref()
        .map(normalize_path)
        .filter(|s| !s.is_empty())
    {
        let matches = |a: &str| {
            a == file || a.ends_with(&format!("/{file}")) || file.ends_with(&format!("/{a}"))
        };
        if let Some(x) = run
            .workers
            .iter()
            .find(|w| w.files_touched.iter().any(|t| matches(t)))
        {
            return Some(x.id.clone());
        }
        let by_task = run
            .tasks
            .iter()
            .find(|t| t.files.iter().any(|t| matches(t)))
            .and_then(|t| t.worker.clone());
        if by_task.is_some() {
            return by_task;
        }
    }
    run.workers.first().map(|w| w.id.clone())
}

/// After a round's findings: back to build, escalate, or on to the gate.
fn after_findings(run: &mut Run, cfg: &EngineCfg, now: u64, fx: &mut Vec<Effect>) {
    let blocking = run.blocking_findings().count();
    let round = run.review_round;
    if blocking == 0 {
        run.reviewer_approved = true;
        enter_gate(run, now, fx);
    } else if run.budget_used(cfg.max_review_rounds) {
        let note = format!(
            "{}/{} rounds used",
            run.shown_round(),
            cfg.max_review_rounds
        );
        halt(run, ReviewHalt::BudgetReached, note);
        run.log(
            MIMIR,
            format!(
                "round {}/{}: budget reached with {blocking} blocking finding(s) open: handed \
                 to you at the gate",
                run.shown_round(),
                cfg.max_review_rounds
            ),
            now,
        );
        enter_gate(run, now, fx);
    } else if run
        .blocking_findings()
        .filter(|f| f.round == round)
        .all(|f| f.unresolved())
    {
        // Nothing new to send: the reviewer only re-raised findings the workers already got.
        let note = format!(
            "only findings already sent were raised in review round {}",
            run.shown_round()
        );
        halt(run, ReviewHalt::Stalled, note);
        run.log(
            MIMIR,
            format!(
                "round {}: only findings already sent to the workers were raised again; \
                 {blocking} blocking finding(s) still open: needs you",
                run.shown_round()
            ),
            now,
        );
        enter_gate(run, now, fx);
    } else if run.approve_findings && !run.findings_to_approve().is_empty() {
        // The user picks which findings go back to the workers (`Event::ApproveFindings`).
        let k = run.findings_to_approve().len();
        run.blocker = Some(Blocker::Findings);
        run.reviewer_approved = false;
        run.log(
            MIMIR,
            format!(
                "round {}: {k} finding(s) wait for you: choose which to act on",
                run.shown_round()
            ),
            now,
        );
    } else {
        rework(run, cfg, now, fx);
    }
}

/// The user answered `Blocker::Findings`: override the skipped findings, then send the
/// rest back to the workers, or go to the gate when nothing blocks any more. The budget
/// and stall checks already passed for this round (`after_findings`).
fn approve_findings(run: &mut Run, skip: &[Id], cfg: &EngineCfg, now: u64, fx: &mut Vec<Effect>) {
    if run.stage != Stage::Review || run.blocker != Some(Blocker::Findings) {
        run.log(
            MIMIR,
            "ignored a findings approval: no findings wait for you",
            now,
        );
        return;
    }
    let pending: Vec<Id> = run
        .findings_to_approve()
        .iter()
        .map(|f| f.id.clone())
        .collect();
    let mut skipped = 0;
    for id in pending.iter().filter(|id| skip.contains(id)) {
        if let Some(f) = mark_overridden(run, id) {
            skipped += 1;
            run.log(
                YOU,
                format!("skipped finding {}: {}", f.id, one_line(&f.text)),
                now,
            );
        }
    }
    let approved = run.findings_to_approve().len();
    run.log(
        YOU,
        format!("approved {approved} finding(s) for rework, skipped {skipped}"),
        now,
    );
    run.blocker = None;
    send_approved(run, cfg, now, fx);
}

/// After the user's approval: the gate when no finding blocks any more, a stall when the
/// only blocking findings left were already sent (nothing new to send), else rework.
fn send_approved(run: &mut Run, cfg: &EngineCfg, now: u64, fx: &mut Vec<Effect>) {
    let blocking = run.blocking_findings().count();
    if blocking == 0 {
        run.reviewer_approved = true;
        enter_gate(run, now, fx);
    } else if run.findings_to_approve().is_empty() {
        let note = format!(
            "only findings already sent are left open after review round {}",
            run.shown_round()
        );
        halt(run, ReviewHalt::Stalled, note);
        run.log(
            MIMIR,
            format!(
                "round {}: nothing left to send to the workers; {blocking} blocking finding(s) \
                 already sent are still open: needs you",
                run.shown_round()
            ),
            now,
        );
        enter_gate(run, now, fx);
    } else {
        rework(run, cfg, now, fx);
    }
}

/// Send each worker its findings of the current round and go back to Build. A worker
/// whose context grew past `cfg.fresh_worker_after` gets them in a fresh pane instead.
fn rework(run: &mut Run, cfg: &EngineCfg, now: u64, fx: &mut Vec<Effect>) {
    let round = run.review_round;
    run.set_stage(Stage::Build, now);
    run.blocker = None;
    run.reviewer_approved = false;
    clear_halt(run);
    let mut sent = 0;
    for i in 0..run.workers.len() {
        let wid = run.workers[i].id.clone();
        let to_send = |f: &Finding| {
            f.round == round
                && !f.overridden
                && !f.muted
                && !f.sent
                && !f.unresolved()
                && f.worker.as_deref() == Some(wid.as_str())
        };
        let mine: Vec<&Finding> = run.findings.iter().filter(|f| to_send(f)).collect();
        if mine.is_empty() {
            continue;
        }
        let text = prompts::worker_findings(round.saturating_sub(run.round_base), &mine);
        for f in run.findings.iter_mut().filter(|f| to_send(f)) {
            f.sent = true;
        }
        // Kept for re-delivery as the findings (a fresh pane's onboarding is not repeated).
        run.rework_prompts.insert(wid.clone(), text.clone());
        let context = cfg
            .pane_context
            .get(&run.workers[i].pane_id)
            .copied()
            .unwrap_or(0);
        let fresh = cfg.fresh_worker_after > 0 && context > cfg.fresh_worker_after;
        let text = if fresh {
            prompts::worker_fresh(run, &run.workers[i], &text)
        } else {
            text
        };
        let w = &mut run.workers[i];
        w.status = WorkerStatus::Rework;
        w.finished_at = None;
        w.progress = 0;
        w.note.clear();
        if fresh {
            fx.push(Effect::RetirePane {
                pane_id: w.pane_id.clone(),
            });
            w.pane_id = new_id();
            let name = w.name.clone();
            fx.push(Effect::SpawnPane {
                pane_id: w.pane_id.clone(),
                role: Role::Worker,
                name: name.clone(),
                prompt: text,
            });
            run.log(
                MIMIR,
                format!(
                    "{name}: context at {}k tokens, fresh pane for this round",
                    context / 1000
                ),
                now,
            );
        } else {
            fx.push(Effect::SendPrompt {
                pane_id: w.pane_id.clone(),
                text,
            });
        }
        sent += 1;
    }
    let carried = run
        .findings
        .iter()
        .filter(|f| f.round == round && !f.overridden && f.unresolved())
        .count();
    let text = if carried > 0 {
        format!(
            "round {}: findings sent back to {sent} worker(s), {carried} unresolved carried",
            run.shown_round()
        )
    } else {
        format!(
            "round {}: findings sent back to {sent} worker(s)",
            run.shown_round()
        )
    };
    run.log(MIMIR, text, now);
    if sent == 0 {
        // Nothing routed (shouldn't happen): review again rather than hang.
        run.set_stage(Stage::Review, now);
        run.blocker = Some(Blocker::Escalation);
    }
}

/// Start a new review round, unless the budget is used up (→ the gate). The round itself
/// only starts once `Event::DiffHashed` shows the worktree diff changed since the last one.
/// `forced`: the user asked for it (full review, extra round): it runs on an unchanged
/// diff too.
fn request_review(
    run: &mut Run,
    cfg: &EngineCfg,
    full: bool,
    forced: bool,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    if run.budget_used(cfg.max_review_rounds) {
        let open = run.blocking_findings().count();
        let note = format!(
            "{}/{} rounds used",
            run.shown_round(),
            cfg.max_review_rounds
        );
        halt(run, ReviewHalt::BudgetReached, note);
        run.log(
            MIMIR,
            format!(
                "review budget reached ({}/{} rounds), {open} blocking finding(s) open: handed \
                 to you at the gate",
                run.shown_round(),
                cfg.max_review_rounds
            ),
            now,
        );
        enter_gate(run, now, fx);
        return;
    }
    clear_halt(run);
    run.set_stage(Stage::Review, now);
    run.blocker = None;
    run.diff_check = Some(DiffCheck { full, forced });
    run.log(
        MIMIR,
        format!(
            "checking the diff before review round {}",
            run.shown_round() + 1
        ),
        now,
    );
    fx.push(Effect::HashDiff);
}

/// The diff fingerprint for a requested review round: start it, or stall when nothing
/// changed since the last round.
fn diff_hashed(
    run: &mut Run,
    hash: Option<String>,
    cfg: &EngineCfg,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    // An escalation raised meanwhile waits for the user (the check stays pending).
    if run.stage != Stage::Review || run.blocker == Some(Blocker::Escalation) {
        return;
    }
    let Some(dc) = run.diff_check.take() else {
        return;
    };
    if !dc.forced && hash.is_some() && hash == run.reviewed_diff {
        let open = run.blocking_findings().count();
        let note = format!("diff unchanged since review round {}", run.shown_round());
        halt(run, ReviewHalt::Stalled, note);
        run.log(
            MIMIR,
            format!(
                "diff unchanged since review round {}: not re-running the reviewer; {open} \
                 blocking finding(s) still open: needs you",
                run.shown_round()
            ),
            now,
        );
        enter_gate(run, now, fx);
        return;
    }
    run.reviewed_diff = hash;
    enter_review(run, cfg, dc.full, now, fx);
}

/// The user explicitly asked for another round although the budget is used up: a new
/// budget starts here (the shown round restarts at 1).
fn grant_budget(run: &mut Run, cfg: &EngineCfg, now: u64) {
    if run.budget_used(cfg.max_review_rounds) {
        run.round_base = run.review_round;
        run.log(
            MIMIR,
            format!("new review budget ({} rounds)", cfg.max_review_rounds),
            now,
        );
    }
}

fn halt(run: &mut Run, why: ReviewHalt, note: String) {
    run.review_halt = Some(why);
    run.halt_note = note;
}

fn clear_halt(run: &mut Run) {
    run.review_halt = None;
    run.halt_note.clear();
}

/// Type the last rework prompt (findings or a send-back note) again into the panes of the
/// workers still on it, after a failure in Build (a failed or dropped delivery). Not a new
/// send: `sent` and the repeat dedupe are unchanged. Returns how many workers got one.
/// `Event::Failed` does not name the pane whose delivery failed, so every worker still in
/// Rework gets it, marked as a resend.
fn redeliver(run: &mut Run, now: u64, fx: &mut Vec<Effect>) -> usize {
    let mut n = 0;
    for w in run
        .workers
        .iter()
        .filter(|w| w.status == WorkerStatus::Rework)
    {
        let Some(text) = run.rework_prompts.get(&w.id) else {
            continue;
        };
        fx.push(Effect::SendPrompt {
            pane_id: w.pane_id.clone(),
            text: prompts::resent(text),
        });
        n += 1;
    }
    if n > 0 {
        run.log(
            MIMIR,
            format!("rework prompt re-delivered to {n} worker(s)"),
            now,
        );
    }
    n
}

fn enter_review(run: &mut Run, cfg: &EngineCfg, full: bool, now: u64, fx: &mut Vec<Effect>) {
    run.review_round = run.review_round.saturating_add(1);
    clear_halt(run);
    start_review_round(run, cfg, full, false, now, fx);
}

/// Review the current round (`run.review_round`): with syna when it is the run's reviewer
/// (unless `builtin`), else with the built-in reviewer pane.
fn start_review_round(
    run: &mut Run,
    cfg: &EngineCfg,
    full: bool,
    builtin: bool,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    run.set_stage(Stage::Review, now);
    run.reviewer_activity.start_round(run.review_round, now);
    run.blocker = None;
    let kind = if full { "full review" } else { "review" };
    if run.reviewer == RunReviewer::Syna && !builtin {
        // A built-in reviewer left from a fallback round has nothing to do now.
        if let Some(p) = &run.reviewer_pane {
            fx.push(Effect::KillPane { pane_id: p.clone() });
        }
        let round = run.review_round;
        let instructions = prompts::syna_instructions(run, full);
        run.syna.round = round;
        run.syna.iteration = None;
        run.syna.error = None;
        run.syna.status = "submitting".into();
        run.syna.full = full;
        fx.push(Effect::SynaReview {
            round,
            instructions,
        });
        run.log(
            MIMIR,
            format!(
                "syna {kind} round {}/{}",
                run.shown_round(),
                cfg.max_review_rounds
            ),
            now,
        );
        return;
    }
    if run.reviewer == RunReviewer::Syna {
        // This round is the built-in reviewer's: late syna results no longer count.
        run.syna.round = 0;
        run.syna.error = None;
    }
    let prompt = prompts::reviewer_round(run, &cfg.base, cfg.max_review_rounds, full);
    match run.reviewer_pane.clone() {
        Some(pane_id) => fx.push(Effect::SendPrompt {
            pane_id,
            text: prompt,
        }),
        None => {
            let pane_id = new_id();
            run.reviewer_pane = Some(pane_id.clone());
            fx.push(Effect::SpawnPane {
                pane_id,
                role: Role::Reviewer,
                name: Role::Reviewer.label().into(),
                prompt,
            });
        }
    }
    run.log(
        MIMIR,
        format!(
            "{kind} round {}/{}",
            run.shown_round(),
            cfg.max_review_rounds
        ),
        now,
    );
}

/// Blocking findings still open (`Run::open_findings`).
fn open_blocking(run: &Run) -> usize {
    run.open_findings().len()
}

/// The gate's ReviewerApproval check for the run's current state.
fn reviewer_check(run: &Run) -> Check {
    let open = open_blocking(run);
    let (state, detail) = match run.review_halt.filter(|_| !run.reviewer_approved) {
        Some(ReviewHalt::BudgetReached) => (
            CheckState::Warn,
            format!("budget reached: {open} blocking finding(s) open"),
        ),
        Some(ReviewHalt::Stalled) => (
            CheckState::Warn,
            format!(
                "stalled: {}; {open} blocking finding(s) open",
                run.halt_note
            ),
        ),
        None if run.reviewer_approved => (
            CheckState::Pass,
            format!("approved in round {}", run.shown_round()),
        ),
        None if run.skip_review => (
            CheckState::Warn,
            if run.review_round == 0 {
                "review skipped"
            } else {
                "review turned off"
            }
            .into(),
        ),
        None => (
            CheckState::Warn,
            format!("not approved: {open} blocking finding(s) open"),
        ),
    };
    Check {
        kind: CheckKind::ReviewerApproval,
        state,
        detail,
    }
}

fn enter_gate(run: &mut Run, now: u64, fx: &mut Vec<Effect>) {
    run.set_stage(Stage::Gate, now);
    run.reviewer_activity.finish(now);
    run.blocker = Some(Blocker::Gate);
    run.syna.error = None;
    fx.push(Effect::RefreshDiff);
    for w in run
        .workers
        .iter_mut()
        .filter(|w| w.status != WorkerStatus::Stopped)
    {
        fx.push(Effect::KillPane {
            pane_id: w.pane_id.clone(),
        });
        w.status = WorkerStatus::Stopped;
    }
    if let Some(p) = &run.reviewer_pane {
        fx.push(Effect::KillPane { pane_id: p.clone() });
    }
    let reviewer = reviewer_check(run);
    let assumptions = if run.assumptions.is_empty() {
        Check {
            kind: CheckKind::Assumptions,
            state: CheckState::Pass,
            detail: "none".into(),
        }
    } else {
        Check {
            kind: CheckKind::Assumptions,
            state: CheckState::Warn,
            detail: format!("{} to confirm", run.assumptions.len()),
        }
    };
    let pending = |kind| Check {
        kind,
        state: CheckState::Pending,
        detail: String::new(),
    };
    run.checks = vec![
        pending(CheckKind::Tests),
        pending(CheckKind::Lint),
        reviewer,
        assumptions,
        pending(CheckKind::Migration),
    ];
    fx.push(Effect::RunChecks);
    if run.pr_draft.title.trim().is_empty()
        && let Some(o) = &run.orchestrator_pane
    {
        fx.push(Effect::SendPrompt {
            pane_id: o.clone(),
            text: prompts::pr_draft_request(run),
        });
    }
    let ready = ready_text(run);
    run.log(MIMIR, ready, now);
}

/// The gate's "waiting for you" message, which depends on the merge plan.
fn ready_text(run: &Run) -> String {
    match run.target {
        Target::Pr => "ready to create the PR: needs you".to_string(),
        Target::LocalMerge if run.in_place => {
            format!("ready to commit on {}: needs you", base_name(run))
        }
        Target::LocalMerge => format!("ready to merge into {}: needs you", base_name(run)),
    }
}

/// Change review, findings approval and merge plan mid-run. Review only affects future
/// rounds; turning findings approval off while findings wait sends them all back.
fn set_options(
    run: &mut Run,
    skip_review: Option<bool>,
    approve: Option<bool>,
    target: Option<Target>,
    cfg: &EngineCfg,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    if matches!(run.stage, Stage::Done | Stage::Failed | Stage::Discarded) {
        run.log(MIMIR, "the run is over: options can't change", now);
        return;
    }
    if let Some(skip) = skip_review
        && skip != run.skip_review
    {
        run.skip_review = skip;
        run.log(
            YOU,
            if skip {
                "turned review off"
            } else {
                "turned review on"
            },
            now,
        );
    }
    if let Some(on) = approve
        && on != run.approve_findings
    {
        run.approve_findings = on;
        run.log(
            YOU,
            if on {
                "review follow-ups: approve each round"
            } else {
                "review follow-ups: automatic"
            },
            now,
        );
        if !on && run.blocker == Some(Blocker::Findings) {
            approve_findings(run, &[], cfg, now, fx);
        }
    }
    let Some(target) = target else { return };
    if target == run.target {
        return;
    }
    if run.in_place && target != Target::LocalMerge {
        run.log(
            MIMIR,
            "merge plan: can't change, the run works in the project folder",
            now,
        );
    } else if run.stage == Stage::Gate && run.blocker != Some(Blocker::Gate) {
        run.log(
            MIMIR,
            "merge plan: can't change once landing has started",
            now,
        );
    } else {
        run.target = target;
        run.log(YOU, format!("merge plan: {}", target.label()), now);
        if run.stage == Stage::Gate {
            let ready = ready_text(run);
            run.log(MIMIR, ready, now);
        }
    }
}

/// End the run: kill its panes and set the final stage. A landed (Done) run keeps its
/// orchestrator for follow-ups until it is archived.
fn finish(run: &mut Run, stage: Stage, now: u64, fx: &mut Vec<Effect>) {
    if stage != Stage::Done
        && let Some(p) = &run.orchestrator_pane
    {
        fx.push(Effect::KillPane { pane_id: p.clone() });
    }
    if let Some(p) = &run.reviewer_pane {
        fx.push(Effect::KillPane { pane_id: p.clone() });
    }
    for w in run.workers.iter_mut() {
        if w.status != WorkerStatus::Stopped {
            fx.push(Effect::KillPane {
                pane_id: w.pane_id.clone(),
            });
        }
        w.status = WorkerStatus::Stopped;
    }
    if let Some(id) = &run.syna.review_id {
        fx.push(Effect::SynaArchive {
            review_id: id.clone(),
        });
    }
    run.blocker = None;
    run.paused = false;
    run.pending_plan = None;
    // A Done run keeps its orchestrator, which takes the waiting messages later.
    if stage != Stage::Done {
        drop_inbox(run, "the run finished", now);
    }
    run.set_stage(stage, now);
}

fn answer_intake(
    run: &mut Run,
    answers: Vec<(Id, String)>,
    mode: AnswerMode,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    if run.stage != Stage::Intake && run.blocker != Some(Blocker::Questions) {
        run.log(MIMIR, "ignored intake answers: no open questions", now);
        return;
    }
    if mode == AnswerMode::Reject {
        run.log(YOU, "rejected the request", now);
        finish(run, Stage::Discarded, now, fx);
        run.archived = true;
        fx.push(Effect::Archive);
        return;
    }
    let mut answered = vec![];
    let mut assumed = vec![];
    for q in run.questions.iter_mut().filter(|q| q.answer.is_none()) {
        let given = answers
            .iter()
            .find(|(id, a)| id == &q.id && !a.trim().is_empty())
            .map(|(_, a)| a.trim().to_string());
        match (given, mode) {
            (Some(a), AnswerMode::Answer) => {
                answered.push((q.text.clone(), a.clone()));
                q.answer = Some(a);
            }
            (given, _) => {
                // Assume (or an unanswered question in Answer mode): record the assumption.
                let choice = given
                    .or_else(|| q.options.first().cloned())
                    .unwrap_or_else(|| "orchestrator's best judgment".into());
                let line = format!("{} → {choice}", q.text.trim());
                q.answer = Some(format!("(assumed) {choice}"));
                assumed.push(line.clone());
                if !run.assumptions.contains(&line) {
                    run.assumptions.push(line);
                }
            }
        }
    }
    run.blocker = None;
    run.set_stage(Stage::Plan, now);
    let text = match (answered.len(), assumed.len()) {
        (a, 0) => format!("answered {a} question(s)"),
        (0, s) => format!("let it assume ({s} assumption(s))"),
        (a, s) => format!("answered {a} question(s), {s} assumed"),
    };
    run.log(YOU, text, now);
    if let Some(o) = &run.orchestrator_pane {
        fx.push(Effect::SendPrompt {
            pane_id: o.clone(),
            text: prompts::intake_answers(&answered, &assumed),
        });
    }
}

/// Mark a finding overridden together with its original and repeats (one finding).
/// Returns it, or None when there is no such finding or it already was overridden.
fn mark_overridden(run: &mut Run, finding_id: &str) -> Option<Finding> {
    let f = run.findings.iter_mut().find(|f| f.id == finding_id)?;
    if f.overridden {
        return None;
    }
    f.overridden = true;
    let f = f.clone();
    let root = f.repeat_of.clone().unwrap_or_else(|| f.id.clone());
    for g in run
        .findings
        .iter_mut()
        .filter(|g| g.id == root || g.repeat_of.as_deref() == Some(root.as_str()))
    {
        g.overridden = true;
    }
    Some(f)
}

fn override_finding(run: &mut Run, finding_id: &str, now: u64, fx: &mut Vec<Effect>) {
    if !run.findings.iter().any(|f| f.id == finding_id) {
        run.log(MIMIR, format!("no finding {finding_id}"), now);
        return;
    }
    let Some(f) = mark_overridden(run, finding_id) else {
        return;
    };
    run.log(
        YOU,
        format!("overrode finding {}: {}", f.id, one_line(&f.text)),
        now,
    );
    if run.stage == Stage::Gate {
        // A run halted at the gate is no longer stuck once nothing blocks.
        if run.review_halt.is_some() && open_blocking(run) == 0 {
            clear_halt(run);
            run.log(MIMIR, "no blocking finding left open", now);
        }
        let check = reviewer_check(run);
        if let Some(c) = run
            .checks
            .iter_mut()
            .find(|c| c.kind == CheckKind::ReviewerApproval)
        {
            *c = check;
        }
        return;
    }
    let cleared = run.blocking_findings().next().is_none();
    if run.stage == Stage::Review
        && run.blocker == Some(Blocker::Escalation)
        && run.syna.error.is_none()
        && cleared
    {
        run.blocker = None;
        enter_gate(run, now, fx);
        return;
    }
    if run.stage == Stage::Build
        && f.round == run.review_round
        && let Some(w) = f.worker.as_deref().and_then(|id| run.worker(id))
        && w.status == WorkerStatus::Rework
    {
        fx.push(Effect::SendPrompt {
            pane_id: w.pane_id.clone(),
            text: prompts::finding_overridden(&f),
        });
    }
}

fn gate_action(run: &mut Run, action: GateAction, cfg: &EngineCfg, now: u64, fx: &mut Vec<Effect>) {
    if run.stage != Stage::Gate {
        run.log(MIMIR, "ignored a gate action outside the gate", now);
        return;
    }
    match action {
        GateAction::Approve { title, body } | GateAction::Draft { title, body }
            if run.blocker != Some(Blocker::Gate) =>
        {
            let _ = (title, body);
            let text = match run.target {
                Target::Pr => "the PR is already being created",
                Target::LocalMerge => "the merge is already running",
            };
            run.log(MIMIR, text, now);
        }
        GateAction::Approve { title, body } if run.target == Target::LocalMerge => {
            merge_local(run, title, body, now, fx)
        }
        GateAction::Draft { .. } if run.target == Target::LocalMerge => {
            run.log(MIMIR, "draft PRs do not apply to a local merge", now);
        }
        GateAction::Approve { title, body } => create_pr(run, title, body, false, now, fx),
        GateAction::Draft { title, body } => create_pr(run, title, body, true, now, fx),
        GateAction::SendBack { note } => {
            if run.workers.is_empty() {
                run.log(MIMIR, "nothing to send back: the run has no workers", now);
                return;
            }
            run.log(YOU, format!("sent back: {}", one_line(&note)), now);
            cancel_syna(run, fx);
            run.set_stage(Stage::Build, now);
            run.blocker = None;
            // The user asked for more work: it gets reviewed, on a new budget if needed.
            clear_halt(run);
            grant_budget(run, cfg, now);
            run.reviewer_approved = false;
            run.checks.clear();
            let text = prompts::send_back(&note);
            for w in run.workers.iter_mut() {
                w.status = WorkerStatus::Rework;
                w.finished_at = None;
                w.progress = 0;
                w.note.clear();
                run.rework_prompts.insert(w.id.clone(), text.clone());
                fx.push(Effect::SendPrompt {
                    pane_id: w.pane_id.clone(),
                    text: text.clone(),
                });
            }
        }
        GateAction::Discard => {
            run.log(YOU, "discarded the run", now);
            finish(run, Stage::Discarded, now, fx);
            run.archived = true;
            fx.push(Effect::Archive);
        }
    }
}

/// Settle the gate's title/body: fall back to the orchestrator's draft (then the run
/// title), make sure the body lists the assumptions, and store it as the run's draft.
fn settle_draft(run: &mut Run, title: String, body: String) -> (String, String) {
    let title = if title.trim().is_empty() {
        if run.pr_draft.title.trim().is_empty() {
            run.title.clone()
        } else {
            run.pr_draft.title.clone()
        }
    } else {
        title.trim().to_string()
    };
    let body = if body.trim().is_empty() {
        run.pr_draft.body.clone()
    } else {
        body
    };
    let body = prompts::body_with_assumptions(&body, &run.assumptions);
    run.pr_draft = PrDraft {
        title: title.clone(),
        body: body.clone(),
    };
    (title, body)
}

fn create_pr(
    run: &mut Run,
    title: String,
    body: String,
    draft: bool,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    let (title, body) = settle_draft(run, title, body);
    run.blocker = None;
    run.log(
        YOU,
        if draft {
            "approved: create a draft PR"
        } else {
            "approved: create the PR"
        },
        now,
    );
    fx.push(Effect::CreatePr { title, body, draft });
}

fn base_name(run: &Run) -> &str {
    if run.base.trim().is_empty() {
        "the base branch"
    } else {
        run.base.trim()
    }
}

fn merge_local(run: &mut Run, title: String, body: String, now: u64, fx: &mut Vec<Effect>) {
    let (title, body) = settle_draft(run, title, body);
    run.blocker = None;
    run.log(YOU, format!("approved: merge into {}", base_name(run)), now);
    run.merge_handoffs = 0;
    fx.push(Effect::MergeLocal { title, body });
}

/// Hand-offs to the orchestrator per merge attempt before giving up.
const MAX_MERGE_HANDOFFS: u8 = 3;

/// The run is landing (approved at the gate: the PR is being created or the local merge
/// runs): what is happening, for messages. None otherwise.
fn landing(run: &Run) -> Option<String> {
    if run.stage != Stage::Gate || run.blocker.is_some() {
        return None;
    }
    Some(match run.target {
        Target::Pr => "the PR is being created".to_string(),
        Target::LocalMerge => format!("is being merged into {}", base_name(run)),
    })
}

/// A local merge is in flight (approved at the gate, not finished or failed yet).
fn merging(run: &Run) -> bool {
    run.target == Target::LocalMerge && run.stage == Stage::Gate && run.blocker.is_none()
}

fn merge_failed(run: &mut Run, error: &str, now: u64) {
    run.blocker = Some(Blocker::Gate);
    run.log(MIMIR, format!("merging failed: {error}"), now);
}

/// The base moved on: ask the orchestrator to merge it into the run's branch.
fn base_moved(run: &mut Run, now: u64, fx: &mut Vec<Effect>) {
    if !merging(run) {
        return;
    }
    let base = base_name(run).to_string();
    let Some(o) = run.orchestrator_pane.clone() else {
        let error = format!("{base} has moved on and the run has no orchestrator to merge it in");
        return merge_failed(run, &error, now);
    };
    if run.merge_handoffs >= MAX_MERGE_HANDOFFS {
        let error =
            format!("{base} is still not merged into the branch after {MAX_MERGE_HANDOFFS} tries");
        return merge_failed(run, &error, now);
    }
    run.merge_handoffs += 1;
    run.log(
        MIMIR,
        format!(
            "{} has moved on: the orchestrator merges it into the branch",
            base_name(run)
        ),
        now,
    );
    fx.push(Effect::SendPrompt {
        pane_id: o,
        text: prompts::merge_base_in(run),
    });
}

fn escalation(
    run: &mut Run,
    action: EscalationAction,
    cfg: &EngineCfg,
    now: u64,
    fx: &mut Vec<Effect>,
) {
    if run.blocker != Some(Blocker::Escalation) {
        run.log(
            MIMIR,
            "ignored an escalation action: nothing is escalated",
            now,
        );
        return;
    }
    let syna_failed = run.stage == Stage::Review && run.syna.error.is_some();
    if matches!(
        action,
        EscalationAction::RetryReview | EscalationAction::BuiltinReview
    ) && !syna_failed
    {
        run.log(
            MIMIR,
            "ignored a review retry: no syna review of this round failed",
            now,
        );
        return;
    }
    if action == EscalationAction::ExtraRound && !run.offers_extra_round() {
        run.log(
            MIMIR,
            "ignored an extra round: no finding of this round blocks",
            now,
        );
        return;
    }
    run.blocker = None;
    match action {
        EscalationAction::RetryReview => {
            run.log(YOU, "retried the syna review", now);
            let full = run.syna.full;
            start_review_round(run, cfg, full, false, now, fx);
        }
        EscalationAction::BuiltinReview => {
            run.log(YOU, "using the built-in reviewer for this round", now);
            let full = run.syna.full;
            start_review_round(run, cfg, full, true, now, fx);
        }
        EscalationAction::ExtraRound => {
            run.log(YOU, "granted an extra round", now);
            grant_budget(run, cfg, now);
            if run.workers.is_empty() {
                run.set_stage(Stage::Plan, now);
                if let Some(o) = &run.orchestrator_pane {
                    fx.push(Effect::SendPrompt {
                        pane_id: o.clone(),
                        text: prompts::replan(),
                    });
                }
            } else if run.stage == Stage::Review
                && let Some(dc) = run.diff_check
            {
                // The round waiting on the diff hash: ask again, as it was asked (an
                // automatic round still stalls on an unchanged diff).
                request_review(run, cfg, dc.full, dc.forced, now, fx);
            } else if run.blocking_findings().any(|f| !f.sent && !f.unresolved()) {
                rework(run, cfg, now, fx);
            } else if run.stage == Stage::Build
                && run.workers.iter().any(|w| w.status == WorkerStatus::Rework)
            {
                // The escalation may be the failed delivery of the rework prompt: deliver it
                // again to the workers still on it (they have not reported done).
                if redeliver(run, now, fx) == 0 {
                    // Nothing to re-deliver: keep the escalation rather than clear it with
                    // no effect.
                    run.blocker = Some(Blocker::Escalation);
                    run.log(
                        MIMIR,
                        "extra round: nothing to re-deliver to the workers still on rework; \
                         send the run to the gate or abort",
                        now,
                    );
                }
            } else {
                request_review(run, cfg, false, true, now, fx);
            }
        }
        EscalationAction::ToGate => {
            run.log(YOU, "sent the run to the gate anyway", now);
            enter_gate(run, now, fx);
        }
        EscalationAction::Abort => {
            run.log(YOU, "aborted the run", now);
            finish(run, Stage::Failed, now, fx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::ReportQuestion;

    const T0: u64 = 1000;

    /// `super::step`, answering `Effect::HashDiff` with a fresh fingerprint (the workers
    /// changed something), so a requested review round starts as before. Tests of the
    /// unchanged-diff stall use `super::step` and feed `Event::DiffHashed` themselves.
    fn step(r: &mut Run, ev: Event, cfg: &EngineCfg, now: u64) -> Vec<Effect> {
        let mut fx = super::step(r, ev, cfg, now);
        if fx.contains(&Effect::HashDiff) {
            let hash = Some(fresh_hash());
            fx.extend(super::step(r, Event::DiffHashed { hash }, cfg, now));
        }
        fx
    }

    fn fresh_hash() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        format!("h{}", N.fetch_add(1, Ordering::Relaxed))
    }

    fn cfg() -> EngineCfg {
        EngineCfg {
            max_review_rounds: 3,
            free_slots: 3,
            base: "main".into(),
            ..Default::default()
        }
    }

    fn started() -> (Run, Vec<Effect>) {
        let mut r = Run::new(
            "abcdef123456".into(),
            "p1".into(),
            "Add rate limiting".into(),
        );
        let fx = step(&mut r, Event::Start, &cfg(), T0);
        (r, fx)
    }

    fn orch(r: &Run) -> Id {
        r.orchestrator_pane.clone().unwrap()
    }
    fn reviewer(r: &Run) -> Id {
        r.reviewer_pane.clone().unwrap()
    }
    fn report(r: &mut Run, pane: &str, report: Report) -> Vec<Effect> {
        step(
            r,
            Event::Report {
                pane_id: pane.into(),
                report,
            },
            &cfg(),
            T0 + 1,
        )
    }
    fn task(title: &str, file: &str, worker: Option<u8>) -> PlannedTask {
        PlannedTask {
            title: title.into(),
            detail: String::new(),
            files: vec![file.into()],
            worker,
            model: None,
            effort: None,
        }
    }
    fn plan(r: &mut Run, tasks: Vec<PlannedTask>) -> Vec<Effect> {
        let o = orch(r);
        report(r, &o, Report::Plan { tasks })
    }
    fn done_all(r: &mut Run) -> Vec<Effect> {
        let mut fx = vec![];
        for p in r
            .workers
            .iter()
            .map(|w| w.pane_id.clone())
            .collect::<Vec<_>>()
        {
            fx = report(
                r,
                &p,
                Report::Done {
                    summary: "did it".into(),
                },
            );
        }
        fx
    }
    fn blocking(worker: &str, text: &str) -> ReportFinding {
        ReportFinding {
            severity: Severity::Blocking,
            worker: Some(worker.into()),
            file: None,
            line: None,
            text: text.into(),
            level: None,
        }
    }
    fn spawns(fx: &[Effect], role: Role) -> usize {
        fx.iter()
            .filter(|e| matches!(e, Effect::SpawnPane { role: r, .. } if *r == role))
            .count()
    }
    fn prompts_to(fx: &[Effect], pane: &str) -> Vec<String> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::SendPrompt { pane_id, text } if pane_id == pane => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
    fn retires(fx: &[Effect]) -> Vec<Id> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::RetirePane { pane_id } => Some(pane_id.clone()),
                _ => None,
            })
            .collect()
    }
    fn kills(fx: &[Effect]) -> Vec<Id> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::KillPane { pane_id } => Some(pane_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Start → plan with two workers → all done → review.
    fn to_review() -> Run {
        let (mut r, _) = started();
        let o = orch(&r);
        report(
            &mut r,
            &o,
            Report::Context {
                title: Some("Rate limit".into()),
                figured_out: vec!["uses axum".into()],
                invariants: vec![],
            },
        );
        plan(
            &mut r,
            vec![
                task("limiter", "src/limit.rs", Some(1)),
                task("config", "src/config.rs", Some(2)),
            ],
        );
        done_all(&mut r);
        assert_eq!(r.stage, Stage::Review);
        r
    }

    /// Every worker reports done without the `HashDiff` auto-reply; returns all effects.
    fn done_all_raw(r: &mut Run) -> Vec<Effect> {
        let mut fx = vec![];
        for p in r
            .workers
            .iter()
            .map(|w| w.pane_id.clone())
            .collect::<Vec<_>>()
        {
            fx.extend(super::step(
                r,
                Event::Report {
                    pane_id: p,
                    report: Report::Done {
                        summary: "did it".into(),
                    },
                },
                &cfg(),
                T0 + 1,
            ));
        }
        fx
    }
    fn hashed(r: &mut Run, hash: &str, cfg: &EngineCfg) -> Vec<Effect> {
        super::step(
            r,
            Event::DiffHashed {
                hash: Some(hash.into()),
            },
            cfg,
            T0 + 2,
        )
    }
    fn reviewer_driven(fx: &[Effect]) -> bool {
        fx.iter().any(|e| {
            matches!(e, Effect::SynaReview { .. })
                || matches!(
                    e,
                    Effect::SpawnPane {
                        role: Role::Reviewer,
                        ..
                    }
                )
        })
    }
    fn worker_prompts(r: &Run, fx: &[Effect]) -> Vec<String> {
        r.workers
            .iter()
            .flat_map(|w| prompts_to(fx, &w.pane_id))
            .collect()
    }

    #[test]
    fn review_budget_is_a_hard_cap() {
        let cfg2 = EngineCfg {
            max_review_rounds: 2,
            ..cfg()
        };
        let mut r = to_review();
        for round in 1..=2u8 {
            assert_eq!(r.review_round, round);
            let rv = reviewer(&r);
            let fx = step(
                &mut r,
                Event::Report {
                    pane_id: rv.clone(),
                    report: Report::Findings {
                        items: vec![blocking("worker-1", &format!("bug {round}"))],
                    },
                },
                &cfg2,
                T0,
            );
            if round == 1 {
                assert_eq!(r.stage, Stage::Build);
                let fx = done_all_raw(&mut r);
                assert!(fx.contains(&Effect::HashDiff));
                assert_eq!(r.review_round, 1, "no round before the diff is hashed");
                assert!(!reviewer_driven(&fx) && prompts_to(&fx, &rv).is_empty());
                let fx = hashed(&mut r, "changed", &cfg2);
                assert_eq!(r.review_round, 2);
                assert_eq!(prompts_to(&fx, &rv).len(), 1);
            } else {
                assert_eq!(r.stage, Stage::Gate);
                assert_eq!(r.blocker, Some(Blocker::Gate));
                assert_eq!(r.review_halt, Some(ReviewHalt::BudgetReached));
                assert_eq!(r.review_round, 2);
                assert!(r.shown_round() <= cfg2.max_review_rounds);
                assert!(!fx.contains(&Effect::HashDiff));
                assert!(!reviewer_driven(&fx) && prompts_to(&fx, &rv).is_empty());
                assert!(worker_prompts(&r, &fx).is_empty());
                assert!(
                    r.log.iter().any(|l| l.text.contains("budget reached")),
                    "{:?}",
                    r.log
                );
            }
        }
        // The user asks for another round: a new budget, the counter restarts at 1.
        let fx = super::step(&mut r, Event::FullReview, &cfg2, T0 + 3);
        assert!(fx.contains(&Effect::HashDiff));
        assert_eq!(r.review_halt, None);
        let same = r.reviewed_diff.clone().unwrap();
        hashed(&mut r, &same, &cfg2);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 3);
        assert_eq!(r.shown_round(), 1);
    }

    #[test]
    fn worker_done_past_the_budget_goes_to_the_gate() {
        let cfg1 = EngineCfg {
            max_review_rounds: 1,
            ..cfg()
        };
        let mut r = to_review();
        // Simulate a persisted run that is already past its budget in Build.
        r.review_round = 5;
        r.set_stage(Stage::Build, T0);
        for w in r.workers.iter_mut() {
            w.status = WorkerStatus::Rework;
        }
        let mut fx = vec![];
        for p in r
            .workers
            .iter()
            .map(|w| w.pane_id.clone())
            .collect::<Vec<_>>()
        {
            fx.extend(super::step(
                &mut r,
                Event::Report {
                    pane_id: p,
                    report: Report::Done {
                        summary: "ok".into(),
                    },
                },
                &cfg1,
                T0 + 1,
            ));
        }
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_round, 5, "never incremented past the budget");
        assert_eq!(r.review_halt, Some(ReviewHalt::BudgetReached));
        assert!(!fx.contains(&Effect::HashDiff) && !reviewer_driven(&fx));
    }

    #[test]
    fn unchanged_diff_stalls_instead_of_reviewing() {
        let mut r = to_review();
        let seen = r.reviewed_diff.clone().unwrap();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        let fx = done_all_raw(&mut r);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(
            r.diff_check,
            Some(DiffCheck {
                full: false,
                forced: false
            })
        );
        assert!(fx.contains(&Effect::HashDiff));
        // A late verdict while the diff is being hashed is refused.
        assert!(check_report(&r, &rv, &Report::Approve { note: None }).is_err());
        let fx = hashed(&mut r, &seen, &cfg());
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert_eq!(r.review_halt, Some(ReviewHalt::Stalled));
        assert_eq!(r.label(), "stalled");
        assert_eq!(r.review_round, 1);
        assert_eq!(r.diff_check, None);
        assert!(prompts_to(&fx, &rv).is_empty() && !reviewer_driven(&fx));
        let rc = r
            .checks
            .iter()
            .find(|c| c.kind == CheckKind::ReviewerApproval)
            .unwrap();
        assert_eq!(
            rc.detail,
            "stalled: diff unchanged since review round 1; 1 blocking finding(s) open"
        );
        assert!(prompts_to(&fx, &orch(&r))[0].contains("bug"));
        // A late hash reply changes nothing.
        let fx = hashed(&mut r, "other", &cfg());
        assert!(fx.is_empty() && r.stage == Stage::Gate);
    }

    #[test]
    fn changed_diff_reviews_as_before() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        done_all_raw(&mut r);
        let fx = hashed(&mut r, "something new", &cfg());
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 2);
        assert_eq!(r.review_halt, None);
        assert_eq!(r.reviewed_diff.as_deref(), Some("something new"));
        assert_eq!(prompts_to(&fx, &rv).len(), 1);
        // A daemon that cannot hash does not block the review.
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        done_all_raw(&mut r);
        let fx = super::step(&mut r, Event::DiffHashed { hash: None }, &cfg(), T0 + 2);
        assert_eq!(r.review_round, 2);
        assert_eq!(prompts_to(&fx, &rv).len(), 1);
    }

    #[test]
    fn repeated_findings_are_not_resent() {
        let mut r = to_review();
        let rv = reviewer(&r);
        let at = |line: u32, text: &str| ReportFinding {
            severity: Severity::Blocking,
            worker: Some("worker-1".into()),
            file: Some("src/limit.rs".into()),
            line: Some(line),
            text: text.into(),
            level: None,
        };
        let fx = report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![at(3, "off by one"), at(9, "missing check")],
            },
        );
        assert!(r.findings.iter().all(|f| f.sent));
        assert_eq!(worker_prompts(&r, &fx).len(), 1);
        done_all(&mut r);
        assert_eq!(r.review_round, 2);
        // Round 2: the same off-by-one (whitespace differs, ./ prefix), a moved line.
        let fx = report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![
                    ReportFinding {
                        file: Some("./src/limit.rs".into()),
                        text: "off  by one ".into(),
                        ..at(3, "")
                    },
                    at(10, "missing check"),
                ],
            },
        );
        let f3 = &r.findings[2];
        let f4 = &r.findings[3];
        assert_eq!(f3.repeat_of.as_deref(), Some("f1"));
        assert!(f3.unresolved() && !f3.sent);
        assert_eq!(f4.repeat_of, None);
        assert!(f4.sent);
        assert_eq!(r.stage, Stage::Build);
        let sent = worker_prompts(&r, &fx);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("missing check") && !sent[0].contains("off by one"));
        assert!(
            r.log
                .iter()
                .any(|l| l.text.contains("1 unresolved repeats")),
            "{:?}",
            r.log
        );
        assert!(
            r.log
                .iter()
                .any(|l| l.text.contains("1 unresolved carried"))
        );
        done_all(&mut r);
        assert_eq!(r.review_round, 3);
        // Round 3 (of a budget of 4): only repeats (one of the repeat, one of the moved
        // finding) → stalled.
        let cfg4 = EngineCfg {
            max_review_rounds: 4,
            ..cfg()
        };
        let fx = step(
            &mut r,
            Event::Report {
                pane_id: rv.clone(),
                report: Report::Findings {
                    items: vec![at(3, "off by one"), at(10, "missing check")],
                },
            },
            &cfg4,
            T0 + 1,
        );
        assert_eq!(r.findings[4].repeat_of.as_deref(), Some("f1"));
        assert_eq!(r.findings[5].repeat_of.as_deref(), Some("f4"));
        assert!(worker_prompts(&r, &fx).is_empty());
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_halt, Some(ReviewHalt::Stalled));
        // The PR draft lists each open issue once (the originals, not the repeats).
        let p = &prompts_to(&fx, &orch(&r))[0];
        assert_eq!(p.matches("off by one").count(), 1, "{p}");
    }

    #[test]
    fn overridden_findings_stay_overridden_when_repeated() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "a"), blocking("worker-2", "b")],
            },
        );
        step(
            &mut r,
            Event::OverrideFinding {
                finding_id: "f1".into(),
            },
            &cfg(),
            T0,
        );
        done_all(&mut r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "a")],
            },
        );
        assert!(r.findings[2].overridden && r.findings[2].unresolved());
        // Nothing blocks: the gate, approved.
        assert_eq!(r.stage, Stage::Gate);
        assert!(r.reviewer_approved);
        assert_eq!(r.review_halt, None);
    }

    #[test]
    fn syna_unchanged_diff_and_repeats_stall() {
        let (mut r, _) = to_syna_review();
        submitted(&mut r, 1, 1);
        let seen = r.reviewed_diff.clone().unwrap();
        ev(
            &mut r,
            Event::SynaDone {
                round: 1,
                verdict: "REQUEST_CHANGES".into(),
                findings: vec![syna_finding(Severity::Blocking, "src/limit.rs", "A1 bug")],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        let fx = done_all_raw(&mut r);
        assert!(syna_reviews(&fx).is_empty());
        // Late syna output for round 1 while the diff is checked does not count.
        ev(
            &mut r,
            Event::SynaDone {
                round: 1,
                verdict: "REQUEST_CHANGES".into(),
                findings: vec![],
            },
        );
        assert_eq!(r.stage, Stage::Review);
        let fx = hashed(&mut r, &seen, &cfg());
        assert!(syna_reviews(&fx).is_empty());
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_halt, Some(ReviewHalt::Stalled));
        assert_eq!(r.review_round, 1);

        // Changed diff, but syna only re-raises what the worker already got → stalled.
        let (mut r, _) = to_syna_review();
        submitted(&mut r, 1, 1);
        ev(
            &mut r,
            Event::SynaDone {
                round: 1,
                verdict: "REQUEST_CHANGES".into(),
                findings: vec![syna_finding(Severity::Blocking, "src/limit.rs", "A1 bug")],
            },
        );
        done_all_raw(&mut r);
        let fx = hashed(&mut r, "new", &cfg());
        assert_eq!(syna_reviews(&fx)[0].0, 2);
        submitted(&mut r, 2, 2);
        let fx = ev(
            &mut r,
            Event::SynaDone {
                round: 2,
                verdict: "REQUEST_CHANGES".into(),
                findings: vec![syna_finding(Severity::Blocking, "src/limit.rs", "A1 bug")],
            },
        );
        assert!(worker_prompts(&r, &fx).is_empty());
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_halt, Some(ReviewHalt::Stalled));
        assert_eq!(r.findings[1].repeat_of.as_deref(), Some("f1"));
    }

    #[test]
    fn full_review_runs_on_an_unchanged_diff() {
        // At the gate, approved.
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        let same = r.reviewed_diff.clone().unwrap();
        super::step(&mut r, Event::FullReview, &cfg(), T0 + 2);
        let fx = hashed(&mut r, &same, &cfg());
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 2);
        assert_eq!(r.review_halt, None);
        assert!(prompts_to(&fx, &rv)[0].contains("whole diff"));
        // Mid-round: the review restarts instead of stalling.
        super::step(&mut r, Event::FullReview, &cfg(), T0 + 3);
        let fx = hashed(&mut r, &same, &cfg());
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 3);
        assert!(!kills(&fx).contains(&rv));
        assert_eq!(prompts_to(&fx, &rv).len(), 1);
    }

    #[test]
    fn escalation_while_hashing_is_kept() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        done_all_raw(&mut r);
        assert!(r.diff_check.is_some());
        super::step(
            &mut r,
            Event::Failed {
                error: "spawn failed".into(),
                fatal: false,
            },
            &cfg(),
            T0 + 2,
        );
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        let pending = r.diff_check;
        assert!(pending.is_some_and(|dc| !dc.forced));
        // The late hash starts nothing and keeps the escalation and the pending check.
        let fx = hashed(&mut r, "new", &cfg());
        assert!(fx.is_empty());
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        assert_eq!(r.diff_check, pending);
        assert_eq!(r.review_round, 1);
        let resolve = |r: &mut Run| {
            super::step(
                r,
                Event::Escalation(EscalationAction::ExtraRound),
                &cfg(),
                T0 + 3,
            )
        };
        // An extra round re-requests the automatic check (no findings re-sent): an
        // unchanged diff still stalls.
        let mut stalled = r.clone();
        let fx = resolve(&mut stalled);
        assert!(worker_prompts(&stalled, &fx).is_empty());
        assert!(fx.contains(&Effect::HashDiff));
        assert_eq!(stalled.diff_check, pending);
        let same = stalled.reviewed_diff.clone().unwrap();
        hashed(&mut stalled, &same, &cfg());
        assert_eq!(stalled.review_halt, Some(ReviewHalt::Stalled));
        assert_eq!(stalled.review_round, 1);
        // A changed diff runs the round.
        resolve(&mut r);
        let fx = hashed(&mut r, "new", &cfg());
        assert_eq!(r.review_round, 2);
        assert_eq!(prompts_to(&fx, &rv).len(), 1);
    }

    #[test]
    fn extra_round_in_build_redelivers_to_workers_still_on_it() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        ev(
            &mut r,
            Event::Failed {
                error: "x".into(),
                fatal: false,
            },
        );
        // The delivery may have failed: the worker still on the findings gets them again
        // (only that worker, and the findings stay one sent finding each).
        let fx = ev(&mut r, Event::Escalation(EscalationAction::ExtraRound));
        let p = worker_prompts(&r, &fx);
        assert_eq!(p.len(), 1);
        assert!(prompts_to(&fx, &r.workers[0].pane_id)[0].contains("bug"));
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.blocker, None);
        assert_eq!(r.findings.len(), 1);
        assert!(r.findings[0].sent);
        // Once the worker reported done, nothing is re-delivered to it.
        let w1 = r.workers[0].pane_id.clone();
        report(
            &mut r,
            &w1,
            Report::Done {
                summary: "x".into(),
            },
        );
        ev(
            &mut r,
            Event::Failed {
                error: "y".into(),
                fatal: false,
            },
        );
        let fx = ev(&mut r, Event::Escalation(EscalationAction::ExtraRound));
        assert!(worker_prompts(&r, &fx).is_empty());
    }

    #[test]
    fn rework_and_send_back_restart_worker_progress() {
        let mut r = to_review();
        let rv = reviewer(&r);
        for w in r.workers.iter_mut() {
            w.progress = 100;
            w.note = "all done".into();
        }
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        let w = r.workers.iter().find(|w| w.name == "worker-1").unwrap();
        assert_eq!(w.status, WorkerStatus::Rework);
        assert_eq!(w.progress, 0);
        assert!(w.note.is_empty());

        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        for w in r.workers.iter_mut() {
            w.progress = 100;
            w.note = "all done".into();
        }
        ev(
            &mut r,
            Event::Gate(GateAction::SendBack {
                note: "more".into(),
            }),
        );
        for w in &r.workers {
            assert_eq!(w.status, WorkerStatus::Rework);
            assert_eq!(w.progress, 0);
            assert!(w.note.is_empty());
        }
    }

    #[test]
    fn extra_round_after_a_failed_send_back_redelivers_the_note() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        ev(
            &mut r,
            Event::Gate(GateAction::SendBack {
                note: "also handle the empty list".into(),
            }),
        );
        ev(
            &mut r,
            Event::Failed {
                error: "resume failed".into(),
                fatal: false,
            },
        );
        assert!(r.offers_extra_round());
        let fx = ev(&mut r, Event::Escalation(EscalationAction::ExtraRound));
        let p = worker_prompts(&r, &fx);
        assert_eq!(p.len(), 2);
        assert!(
            p.iter()
                .all(|t| t.contains("also handle the empty list") && t.contains("Resent")),
            "{p:?}"
        );
        assert_eq!(r.blocker, None);
        assert_eq!(r.stage, Stage::Build);
    }

    #[test]
    fn extra_round_after_a_send_back_from_a_stalled_gate_sends_the_note() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "old bug")],
            },
        );
        done_all_raw(&mut r);
        let same = r.reviewed_diff.clone().unwrap();
        hashed(&mut r, &same, &cfg());
        assert_eq!(r.review_halt, Some(ReviewHalt::Stalled));
        ev(
            &mut r,
            Event::Gate(GateAction::SendBack {
                note: "fix the null check".into(),
            }),
        );
        ev(
            &mut r,
            Event::Failed {
                error: "x".into(),
                fatal: false,
            },
        );
        let fx = ev(&mut r, Event::Escalation(EscalationAction::ExtraRound));
        let p = prompts_to(&fx, &r.workers[0].pane_id);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("fix the null check") && !p[0].contains("old bug"));
    }

    #[test]
    fn extra_round_with_nothing_to_redeliver_keeps_the_escalation() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        // As if saved before rework prompts were recorded.
        r.rework_prompts.clear();
        ev(
            &mut r,
            Event::Failed {
                error: "x".into(),
                fatal: false,
            },
        );
        let fx = ev(&mut r, Event::Escalation(EscalationAction::ExtraRound));
        assert!(worker_prompts(&r, &fx).is_empty());
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        assert!(r.needs_you() && r.stuck());
    }

    #[test]
    fn extra_round_offered_for_a_pending_check_after_an_approved_round() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        ev(
            &mut r,
            Event::Gate(GateAction::SendBack {
                note: "more".into(),
            }),
        );
        done_all_raw(&mut r);
        assert!(r.diff_check.is_some());
        ev(
            &mut r,
            Event::Failed {
                error: "x".into(),
                fatal: false,
            },
        );
        assert!(r.offers_extra_round());
        let fx = super::step(
            &mut r,
            Event::Escalation(EscalationAction::ExtraRound),
            &cfg(),
            T0 + 3,
        );
        assert!(fx.contains(&Effect::HashDiff));
        let fx = hashed(&mut r, "sent-back work", &cfg());
        assert_eq!(r.review_round, 2);
        assert_eq!(prompts_to(&fx, &rv).len(), 1);
    }

    #[test]
    fn nit_raised_again_as_blocking_is_new() {
        let mut r = to_review();
        let rv = reviewer(&r);
        let item = |severity| ReportFinding {
            severity,
            worker: Some("worker-1".into()),
            file: Some("src/a.rs".into()),
            line: Some(10),
            text: "handle None".into(),
            level: None,
        };
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![item(Severity::Nit), blocking("worker-2", "other")],
            },
        );
        assert!(r.findings[0].sent);
        done_all(&mut r);
        let fx = report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![item(Severity::Blocking)],
            },
        );
        assert_eq!(r.findings[2].repeat_of, None);
        assert_eq!(r.stage, Stage::Build);
        assert!(worker_prompts(&r, &fx)[0].contains("handle None"));
    }

    #[test]
    fn send_back_after_budget_reached_is_reviewed() {
        let cfg1 = EngineCfg {
            max_review_rounds: 1,
            ..cfg()
        };
        let mut r = to_review();
        let rv = reviewer(&r);
        super::step(
            &mut r,
            Event::Report {
                pane_id: rv.clone(),
                report: Report::Findings {
                    items: vec![blocking("worker-1", "bug")],
                },
            },
            &cfg1,
            T0,
        );
        assert_eq!(r.review_halt, Some(ReviewHalt::BudgetReached));
        assert!(!r.halt_note.is_empty());
        super::step(
            &mut r,
            Event::Gate(GateAction::SendBack {
                note: "fix the null check".into(),
            }),
            &cfg1,
            T0 + 1,
        );
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.review_halt, None);
        assert!(r.halt_note.is_empty());
        assert_ne!(r.label(), "budget reached");
        for p in r
            .workers
            .iter()
            .map(|w| w.pane_id.clone())
            .collect::<Vec<_>>()
        {
            super::step(
                &mut r,
                Event::Report {
                    pane_id: p,
                    report: Report::Done {
                        summary: "ok".into(),
                    },
                },
                &cfg1,
                T0 + 2,
            );
        }
        assert_eq!(r.stage, Stage::Review);
        let fx = hashed(&mut r, "fixed", &cfg1);
        assert_eq!(r.review_round, 2);
        assert_eq!(r.shown_round(), 1);
        assert_eq!(prompts_to(&fx, &rv).len(), 1);
    }

    #[test]
    fn override_at_a_halted_gate_clears_the_halt() {
        let cfg1 = EngineCfg {
            max_review_rounds: 1,
            ..cfg()
        };
        let mut r = to_review();
        let rv = reviewer(&r);
        super::step(
            &mut r,
            Event::Report {
                pane_id: rv,
                report: Report::Findings {
                    items: vec![blocking("worker-1", "bug")],
                },
            },
            &cfg1,
            T0,
        );
        assert!(r.stuck());
        ev(
            &mut r,
            Event::OverrideFinding {
                finding_id: "f1".into(),
            },
        );
        assert_eq!(r.review_halt, None);
        assert!(!r.stuck());
        assert_eq!(r.label(), "gate");
        let rc = r
            .checks
            .iter()
            .find(|c| c.kind == CheckKind::ReviewerApproval)
            .unwrap();
        assert_eq!(rc.detail, "not approved: 0 blocking finding(s) open");
    }

    #[test]
    fn override_at_a_halted_gate_ignores_fixed_earlier_findings() {
        let cfg2 = EngineCfg {
            max_review_rounds: 2,
            ..cfg()
        };
        let mut r = to_review();
        let rv = reviewer(&r);
        for text in ["A", "B"] {
            super::step(
                &mut r,
                Event::Report {
                    pane_id: rv.clone(),
                    report: Report::Findings {
                        items: vec![blocking("worker-1", text)],
                    },
                },
                &cfg2,
                T0,
            );
            if r.stage == Stage::Build {
                done_all(&mut r);
            }
        }
        assert_eq!(r.review_halt, Some(ReviewHalt::BudgetReached));
        let open: Vec<_> = r.open_findings().iter().map(|f| f.text.clone()).collect();
        assert_eq!(open, vec!["B".to_string()]);
        ev(
            &mut r,
            Event::OverrideFinding {
                finding_id: "f2".into(),
            },
        );
        assert_eq!(r.review_halt, None);
        assert!(!r.stuck());
    }

    #[test]
    fn findings_saved_before_sent_tracking_count_as_sent() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        done_all(&mut r);
        // As loaded from a run saved before the upgrade.
        r.sent_tracked = false;
        r.findings[0].sent = false;
        let fx = report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "bug")],
            },
        );
        assert!(r.sent_tracked);
        assert_eq!(r.findings[1].repeat_of.as_deref(), Some("f1"));
        assert!(worker_prompts(&r, &fx).is_empty());
        assert_eq!(r.review_halt, Some(ReviewHalt::Stalled));
        let rc = r
            .checks
            .iter()
            .find(|c| c.kind == CheckKind::ReviewerApproval)
            .unwrap();
        assert!(
            rc.detail.contains("only findings already sent"),
            "{}",
            rc.detail
        );
        assert!(
            rc.detail.ends_with("1 blocking finding(s) open"),
            "{}",
            rc.detail
        );
    }

    #[test]
    fn long_worker_context_gets_a_fresh_pane() {
        let mut r = to_review();
        let (p1, p2) = (r.workers[0].pane_id.clone(), r.workers[1].pane_id.clone());
        let c = EngineCfg {
            fresh_worker_after: 120_000,
            pane_context: [(p1.clone(), 150_000), (p2.clone(), 90_000)].into(),
            ..cfg()
        };
        let rv = reviewer(&r);
        let fx = step(
            &mut r,
            Event::Report {
                pane_id: rv,
                report: Report::Findings {
                    items: vec![blocking("w1", "off by one"), blocking("w2", "typo")],
                },
            },
            &c,
            T0 + 2,
        );
        assert_eq!(r.stage, Stage::Build);
        // worker-1 is over the limit: its old pane stops, a new one gets everything.
        assert_eq!(retires(&fx), std::slice::from_ref(&p1));
        assert!(kills(&fx).is_empty());
        let new = r.workers[0].pane_id.clone();
        assert_ne!(new, p1);
        let spawned: Vec<&String> = fx
            .iter()
            .filter_map(|e| match e {
                Effect::SpawnPane {
                    pane_id,
                    role: Role::Worker,
                    prompt,
                    ..
                } if *pane_id == new => Some(prompt),
                _ => None,
            })
            .collect();
        assert_eq!(spawned.len(), 1);
        assert!(spawned[0].contains("take over"), "{}", spawned[0]);
        assert!(spawned[0].contains("limiter"), "{}", spawned[0]);
        assert!(spawned[0].contains("off by one"), "{}", spawned[0]);
        assert_eq!(r.workers[0].status, WorkerStatus::Rework);
        assert!(
            r.log
                .iter()
                .any(|l| l.text.contains("worker-1: context at 150k"))
        );
        // worker-2 is under it: findings typed into its existing pane.
        assert_eq!(r.workers[1].pane_id, p2);
        assert!(prompts_to(&fx, &p2)[0].contains("typo"));

        // Disabled (0): nobody gets a fresh pane.
        let mut r = to_review();
        let p1 = r.workers[0].pane_id.clone();
        let c = EngineCfg {
            pane_context: [(p1.clone(), 900_000)].into(),
            ..cfg()
        };
        let rv = reviewer(&r);
        let fx = step(
            &mut r,
            Event::Report {
                pane_id: rv,
                report: Report::Findings {
                    items: vec![blocking("w1", "x")],
                },
            },
            &c,
            T0 + 2,
        );
        assert!(kills(&fx).is_empty());
        assert_eq!(r.workers[0].pane_id, p1);
    }

    #[test]
    fn context_stores_invariants_deduped() {
        let (mut r, _) = started();
        let o = orch(&r);
        for inv in [vec![" A holds ", "", "B holds"], vec!["A holds", "C holds"]] {
            report(
                &mut r,
                &o,
                Report::Context {
                    title: None,
                    figured_out: vec![],
                    invariants: inv.into_iter().map(String::from).collect(),
                },
            );
        }
        assert_eq!(r.invariants, vec!["A holds", "B holds", "C holds"]);
        assert!(r.log.iter().any(|l| l.text.contains("2 invariant(s)")));
    }

    #[test]
    fn happy_path() {
        let (mut r, fx) = started();
        assert_eq!(r.stage, Stage::Intake);
        assert_eq!(fx[0], Effect::CreateSession);
        assert_eq!(spawns(&fx, Role::Orchestrator), 1);

        let o = orch(&r);
        report(
            &mut r,
            &o,
            Report::Context {
                title: Some("Rate limit".into()),
                figured_out: vec!["axum".into()],
                invariants: vec![],
            },
        );
        assert_eq!(r.title, "Rate limit");
        assert_eq!(r.stage, Stage::Plan);

        let fx = plan(
            &mut r,
            vec![
                task("a", "src/a.rs", Some(1)),
                task("b", "src/b.rs", Some(2)),
            ],
        );
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.workers.len(), 2);
        assert_eq!(spawns(&fx, Role::Worker), 2);
        assert_eq!(r.tasks[1].worker.as_deref(), Some("w2"));

        let w1 = r.workers[0].pane_id.clone();
        let fx = report(
            &mut r,
            &w1,
            Report::Progress {
                pct: 40,
                note: "halfway".into(),
            },
        );
        assert_eq!(fx, vec![Effect::RefreshDiff]);
        assert_eq!(r.workers[0].status, WorkerStatus::Working);
        assert_eq!(r.tasks[0].status, TaskStatus::InProgress);

        let fx = done_all(&mut r);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 1);
        assert_eq!(spawns(&fx, Role::Reviewer), 1);

        let rv = reviewer(&r);
        let fx = report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert!(r.needs_you());
        assert!(fx.contains(&Effect::RunChecks));
        // Workers and reviewer are killed; the orchestrator is asked for the PR draft.
        let k = kills(&fx);
        assert_eq!(k.len(), 3);
        assert!(r.workers.iter().all(|w| w.status == WorkerStatus::Stopped));
        assert_eq!(r.active_workers(), 0);
        assert_eq!(prompts_to(&fx, &o).len(), 1);
        assert_eq!(r.checks.len(), 5);

        report(
            &mut r,
            &o,
            Report::PrDraft {
                title: "Add rate limiting".into(),
                body: "## Summary".into(),
            },
        );
        let fx = step(
            &mut r,
            Event::ChecksDone {
                checks: vec![Check {
                    kind: CheckKind::Tests,
                    state: CheckState::Pass,
                    detail: String::new(),
                }],
            },
            &cfg(),
            T0 + 2,
        );
        assert!(fx.is_empty());
        assert_eq!(
            r.checks
                .iter()
                .find(|c| c.kind == CheckKind::Tests)
                .unwrap()
                .state,
            CheckState::Pass
        );

        let fx = step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0 + 3,
        );
        assert_eq!(
            fx,
            vec![Effect::CreatePr {
                title: "T".into(),
                body: "B".into(),
                draft: false
            }]
        );
        assert!(!r.needs_you());
        // A second approve while creating is ignored.
        assert!(
            step(
                &mut r,
                Event::Gate(GateAction::Approve {
                    title: "T".into(),
                    body: "B".into()
                }),
                &cfg(),
                T0 + 3
            )
            .is_empty()
        );

        let fx = step(
            &mut r,
            Event::PrCreated {
                url: Some("https://x/pr/1".into()),
            },
            &cfg(),
            T0 + 4,
        );
        assert_eq!(r.stage, Stage::Done);
        assert_eq!(r.pr_url.as_deref(), Some("https://x/pr/1"));
        // The already-stopped reviewer (kills are idempotent); the orchestrator stays for
        // follow-ups and hears that the run landed. The run is not archived.
        assert_eq!(kills(&fx), vec![rv]);
        let p = prompts_to(&fx, &o);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("https://x/pr/1") && p[0].contains("mimir report plan"));
        assert!(!fx.contains(&Effect::Archive));
        assert!(!r.archived && !r.is_closed());
        assert_eq!(r.log.last().unwrap().text, "PR created: https://x/pr/1");
        assert!(r.log.len() > 8);
    }

    #[test]
    fn ask_then_assume() {
        let (mut r, _) = started();
        let o = orch(&r);
        report(
            &mut r,
            &o,
            Report::Ask {
                questions: vec![
                    ReportQuestion {
                        text: "Per user or per IP?".into(),
                        options: vec!["per user".into(), "per IP".into()],
                    },
                    ReportQuestion {
                        text: "Limit?".into(),
                        options: vec![],
                    },
                ],
            },
        );
        assert_eq!(r.blocker, Some(Blocker::Questions));
        assert!(r.needs_you());
        assert_eq!(r.label(), "needs you");
        let fx = step(
            &mut r,
            Event::AnswerIntake {
                answers: vec![],
                mode: AnswerMode::Assume,
            },
            &cfg(),
            T0 + 1,
        );
        assert_eq!(r.blocker, None);
        assert_eq!(r.stage, Stage::Plan);
        assert_eq!(
            r.assumptions,
            vec![
                "Per user or per IP? → per user",
                "Limit? → orchestrator's best judgment"
            ]
        );
        let p = prompts_to(&fx, &o);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("Assumptions"));
        // The PR body gets an Assumptions section if the draft lacks one.
        plan(&mut r, vec![task("a", "a.rs", None)]);
        done_all(&mut r);
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(
            r.checks
                .iter()
                .find(|c| c.kind == CheckKind::Assumptions)
                .unwrap()
                .state,
            CheckState::Warn
        );
        let fx = step(
            &mut r,
            Event::Gate(GateAction::Draft {
                title: "T".into(),
                body: "Body".into(),
            }),
            &cfg(),
            T0 + 2,
        );
        match &fx[0] {
            Effect::CreatePr { body, draft, .. } => {
                assert!(*draft);
                assert!(body.contains("## Assumptions\n- Per user or per IP? → per user"));
            }
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn answer_some_assume_rest() {
        let (mut r, _) = started();
        let o = orch(&r);
        report(
            &mut r,
            &o,
            Report::Ask {
                questions: vec![
                    ReportQuestion {
                        text: "A?".into(),
                        options: vec![],
                    },
                    ReportQuestion {
                        text: "B?".into(),
                        options: vec!["b1".into()],
                    },
                ],
            },
        );
        let fx = step(
            &mut r,
            Event::AnswerIntake {
                answers: vec![("q1".into(), "yes".into())],
                mode: AnswerMode::Answer,
            },
            &cfg(),
            T0 + 1,
        );
        assert_eq!(r.questions[0].answer.as_deref(), Some("yes"));
        assert_eq!(r.assumptions, vec!["B? → b1"]);
        assert!(prompts_to(&fx, &o)[0].contains("-> yes"));
    }

    #[test]
    fn plan_picks_worker_models() {
        let (mut r, _) = started();
        let m = |title: &str, file: &str, worker: Option<u8>, model: Option<&str>| PlannedTask {
            model: model.map(str::to_string),
            ..task(title, file, worker)
        };
        plan(
            &mut r,
            vec![
                m("a", "a", Some(1), Some("haiku")),
                // Grouped with a haiku task: the worker runs the stronger model.
                m("b", "b", Some(1), Some("Claude-Opus-5-5")),
                m("c", "c", Some(2), Some("sonnet")),
                // No pick (or an unknown one): the configured default.
                m("d", "d", None, Some("gpt")),
            ],
        );
        let models: Vec<Option<&str>> = r.workers.iter().map(|w| w.model.as_deref()).collect();
        assert_eq!(models, [Some("opus"), Some("sonnet"), None]);
        assert!(
            r.log
                .iter()
                .any(|l| l.text.contains("(worker-1 opus, worker-2 sonnet)"))
        );
    }

    #[test]
    fn plan_picks_worker_efforts() {
        let (mut r, _) = started();
        let e = |title: &str, worker: Option<u8>, effort: Option<&str>| PlannedTask {
            effort: effort.map(str::to_string),
            ..task(title, title, worker)
        };
        plan(
            &mut r,
            vec![
                e("a", Some(1), Some("low")),
                // Grouped with a low task: the worker runs the higher effort.
                e("b", Some(1), Some("High")),
                e("c", Some(2), Some("medium")),
                // No pick (or an unknown one): the configured default.
                e("d", None, Some("ultra")),
            ],
        );
        let efforts: Vec<Option<&str>> = r.workers.iter().map(|w| w.effort.as_deref()).collect();
        assert_eq!(efforts, [Some("high"), Some("medium"), None]);
        assert!(
            r.log
                .iter()
                .any(|l| l.text.contains("(worker-1 high, worker-2 medium)"))
        );
    }

    #[test]
    fn ask_then_reject() {
        let (mut r, _) = started();
        let o = orch(&r);
        report(
            &mut r,
            &o,
            Report::Ask {
                questions: vec![ReportQuestion {
                    text: "Really?".into(),
                    options: vec![],
                }],
            },
        );
        let fx = step(
            &mut r,
            Event::AnswerIntake {
                answers: vec![],
                mode: AnswerMode::Reject,
            },
            &cfg(),
            T0 + 1,
        );
        assert_eq!(r.stage, Stage::Discarded);
        assert!(!r.needs_you());
        assert_eq!(kills(&fx), vec![o]);
        assert!(fx.contains(&Effect::Archive));
        // Finished runs ignore everything but log lines.
        assert!(step(&mut r, Event::Start, &cfg(), T0 + 2).is_empty());
    }

    #[test]
    fn findings_loop_and_budget() {
        let mut r = to_review();
        let w2 = r.workers[1].pane_id.clone();
        for round in 1..=3u8 {
            assert_eq!(r.review_round, round);
            let rv = reviewer(&r);
            let fx = report(
                &mut r,
                &rv,
                Report::Findings {
                    items: vec![
                        blocking("worker-2", &format!("missing test {round}")),
                        ReportFinding {
                            severity: Severity::Nit,
                            worker: None,
                            file: Some("./src/limit.rs".into()),
                            line: Some(3),
                            text: format!("naming {round}"),
                            level: None,
                        },
                    ],
                },
            );
            // Routing: by name, and by task file for the nit.
            let last = r.findings.len();
            assert_eq!(r.findings[last - 2].worker.as_deref(), Some("w2"));
            assert_eq!(r.findings[last - 1].worker.as_deref(), Some("w1"));
            assert_eq!(r.findings[last - 1].file.as_deref(), Some("src/limit.rs"));
            if round < 3 {
                assert_eq!(r.stage, Stage::Build);
                assert_eq!(r.workers[1].status, WorkerStatus::Rework);
                let p = prompts_to(&fx, &w2);
                assert_eq!(p.len(), 1);
                assert!(p[0].contains("missing test"));
                // worker-1 got its nit too.
                assert_eq!(prompts_to(&fx, &r.workers[0].pane_id).len(), 1);
                let fx = done_all(&mut r);
                assert_eq!(r.stage, Stage::Review);
                // The reviewer is reused (prompted, not respawned) and told about the previous findings.
                let p = prompts_to(&fx, &rv);
                assert_eq!(p.len(), 1);
                assert!(p[0].contains("missing test"));
            } else {
                // Budget reached: handed to the user at the gate, no round 4.
                assert_eq!(r.stage, Stage::Gate);
                assert_eq!(r.blocker, Some(Blocker::Gate));
                assert_eq!(r.review_halt, Some(ReviewHalt::BudgetReached));
                assert_eq!(r.label(), "budget reached");
                assert!(r.needs_you() && r.stuck());
                assert_eq!(r.review_round, 3);
                assert!(prompts_to(&fx, &w2).is_empty());
                assert_eq!(spawns(&fx, Role::Reviewer), 0);
                let rc = r
                    .checks
                    .iter()
                    .find(|c| c.kind == CheckKind::ReviewerApproval)
                    .unwrap();
                assert_eq!(rc.state, CheckState::Warn);
                // Only this round's finding is open (earlier ones were fixed).
                assert_eq!(rc.detail, "budget reached: 1 blocking finding(s) open");
                // The orchestrator is asked to list the unresolved findings.
                let p = &prompts_to(&fx, &orch(&r))[0];
                assert!(
                    p.contains("missing test 3") && !p.contains("missing test 1"),
                    "{p}"
                );
            }
        }
        // A full review at the gate starts a new budget: the shown round restarts at 1. It
        // runs although the diff did not change (the user asked for it).
        let same = r.reviewed_diff.clone().unwrap();
        let mut fx = super::step(&mut r, Event::FullReview, &cfg(), T0 + 5);
        fx.extend(hashed(&mut r, &same, &cfg()));
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 4);
        assert_eq!(r.round_base, 3);
        assert_eq!(r.shown_round(), 1);
        assert_eq!(r.review_halt, None);
        assert_eq!(prompts_to(&fx, &reviewer(&r)).len(), 1);
    }

    #[test]
    fn escalation_abort() {
        let mut r = to_review();
        let cfg1 = EngineCfg {
            max_review_rounds: 1,
            ..cfg()
        };
        step(
            &mut r,
            Event::Failed {
                error: "x".into(),
                fatal: false,
            },
            &cfg1,
            T0,
        );
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        let fx = step(
            &mut r,
            Event::Escalation(EscalationAction::Abort),
            &cfg1,
            T0,
        );
        assert_eq!(r.stage, Stage::Failed);
        assert_eq!(kills(&fx).len(), 4);
    }

    #[test]
    fn override_unblocks_escalation() {
        let mut r = to_review();
        let cfg1 = EngineCfg {
            max_review_rounds: 1,
            ..cfg()
        };
        // Blocking findings of an earlier round, then a failed step escalates the review.
        for (i, w) in ["w1", "w2"].into_iter().enumerate() {
            r.findings.push(Finding {
                id: format!("f{}", i + 1),
                severity: Severity::Blocking,
                worker: Some(w.into()),
                file: None,
                line: None,
                text: format!("problem {i}"),
                round: 1,
                overridden: false,
                sent: true,
                repeat_of: None,
                level: None,
                muted: false,
            });
        }
        step(
            &mut r,
            Event::Failed {
                error: "x".into(),
                fatal: false,
            },
            &cfg1,
            T0,
        );
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        step(
            &mut r,
            Event::OverrideFinding {
                finding_id: "f1".into(),
            },
            &cfg1,
            T0,
        );
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        let fx = step(
            &mut r,
            Event::OverrideFinding {
                finding_id: "f2".into(),
            },
            &cfg1,
            T0,
        );
        assert_eq!(r.stage, Stage::Gate);
        assert!(fx.contains(&Effect::RunChecks));
    }

    #[test]
    fn override_during_rework_tells_worker() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("1", "a")],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        let w1 = r.workers[0].pane_id.clone();
        let fx = step(
            &mut r,
            Event::OverrideFinding {
                finding_id: "f1".into(),
            },
            &cfg(),
            T0,
        );
        assert!(prompts_to(&fx, &w1)[0].contains("overrode"));
    }

    #[test]
    fn nits_only_go_to_gate() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![ReportFinding {
                    severity: Severity::Nit,
                    worker: None,
                    file: None,
                    line: None,
                    text: "meh".into(),
                    level: None,
                }],
            },
        );
        assert_eq!(r.stage, Stage::Gate);
        assert!(r.reviewer_approved);
    }

    #[test]
    fn gate_send_back_resumes_workers() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Approve {
                note: Some("lgtm".into()),
            },
        );
        assert_eq!(r.stage, Stage::Gate);
        let fx = step(
            &mut r,
            Event::Gate(GateAction::SendBack {
                note: "rename the flag".into(),
            }),
            &cfg(),
            T0 + 2,
        );
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.blocker, None);
        assert!(r.checks.is_empty());
        for w in &r.workers {
            assert_eq!(w.status, WorkerStatus::Rework);
            assert_eq!(w.finished_at, None);
            assert!(prompts_to(&fx, &w.pane_id)[0].contains("rename the flag"));
        }
        let fx = done_all(&mut r);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 2);
        // The (killed) reviewer is prompted again; the daemon resumes it.
        assert_eq!(prompts_to(&fx, &rv).len(), 1);
    }

    #[test]
    fn gate_discard() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        let fx = step(&mut r, Event::Gate(GateAction::Discard), &cfg(), T0);
        assert_eq!(r.stage, Stage::Discarded);
        assert!(fx.contains(&Effect::Archive));
        // Workers are already stopped: orchestrator + reviewer (kills are idempotent).
        assert_eq!(kills(&fx).len(), 2);
    }

    #[test]
    fn pr_failure_returns_to_gate() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: String::new(),
                body: String::new(),
            }),
            &cfg(),
            T0,
        );
        assert_eq!(r.pr_draft.title, "Rate limit");
        step(
            &mut r,
            Event::PrFailed {
                error: "no remote".into(),
            },
            &cfg(),
            T0,
        );
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.blocker, Some(Blocker::Gate));
    }

    /// A run at the gate that lands with a local merge into `main`.
    fn local_merge_at_gate() -> Run {
        let mut r = to_review();
        r.target = Target::LocalMerge;
        r.base = "main".into();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        assert!(
            r.log
                .last()
                .unwrap()
                .text
                .contains("ready to merge into main")
        );
        r
    }

    #[test]
    fn in_place_gate_log_line() {
        let mut r = to_review();
        r.target = Target::LocalMerge;
        r.in_place = true;
        r.base = "main".into();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        assert!(
            r.log
                .last()
                .unwrap()
                .text
                .contains("ready to commit on main: needs you")
        );
    }

    #[test]
    fn local_merge_happy_path() {
        let mut r = local_merge_at_gate();
        let fx = step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0 + 1,
        );
        assert_eq!(
            fx,
            vec![Effect::MergeLocal {
                title: "T".into(),
                body: "B".into()
            }]
        );
        assert!(!r.needs_you());
        assert_eq!(r.log.last().unwrap().text, "approved: merge into main");
        // A second approve while merging is ignored.
        assert!(
            step(
                &mut r,
                Event::Gate(GateAction::Approve {
                    title: "T".into(),
                    body: "B".into()
                }),
                &cfg(),
                T0 + 1
            )
            .is_empty()
        );
        step(
            &mut r,
            Event::Merged {
                into: "main".into(),
                commit: Some("abc1234".into()),
            },
            &cfg(),
            T0 + 2,
        );
        assert_eq!(r.stage, Stage::Done);
        assert_eq!(r.merged_into.as_deref(), Some("main"));
        assert!(r.pr_url.is_none());
        assert!(r.log.iter().any(|l| l.text == "merged into main (abc1234)"));
    }

    #[test]
    fn local_merge_dry_run_and_assumptions() {
        let mut r = local_merge_at_gate();
        r.assumptions.push("X → y".into());
        let fx = step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: String::new(),
                body: "Body".into(),
            }),
            &cfg(),
            T0 + 1,
        );
        match &fx[0] {
            Effect::MergeLocal { title, body } => {
                assert_eq!(title, "Rate limit");
                assert!(body.contains("## Assumptions\n- X → y"));
            }
            e => panic!("{e:?}"),
        }
        step(
            &mut r,
            Event::Merged {
                into: "main".into(),
                commit: None,
            },
            &cfg(),
            T0 + 2,
        );
        assert_eq!(r.stage, Stage::Done);
        assert!(r.log.iter().any(|l| l.text == "merged into main (dry run)"));
    }

    #[test]
    fn local_merge_refuses_draft() {
        let mut r = local_merge_at_gate();
        let fx = step(
            &mut r,
            Event::Gate(GateAction::Draft {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0 + 1,
        );
        assert!(fx.is_empty());
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert_eq!(
            r.log.last().unwrap().text,
            "draft PRs do not apply to a local merge"
        );
    }

    #[test]
    fn merge_failure_returns_to_gate() {
        let mut r = local_merge_at_gate();
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: String::new(),
                body: String::new(),
            }),
            &cfg(),
            T0,
        );
        step(
            &mut r,
            Event::MergeFailed {
                error: "conflict".into(),
            },
            &cfg(),
            T0,
        );
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert!(r.merged_into.is_none());
        assert_eq!(r.log.last().unwrap().text, "merging failed: conflict");
    }

    #[test]
    fn moved_base_goes_to_the_orchestrator() {
        let mut r = local_merge_at_gate();
        let o = orch(&r);
        let ready = |r: &mut Run| {
            step(
                r,
                Event::Report {
                    pane_id: o.clone(),
                    report: Report::MergeReady { note: None },
                },
                &cfg(),
                T0,
            )
        };
        // Not merging yet: merge reports are ignored.
        assert!(ready(&mut r).is_empty());
        assert_eq!(r.blocker, Some(Blocker::Gate));

        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0,
        );
        let fx = step(&mut r, Event::BaseMoved, &cfg(), T0);
        match &fx[..] {
            [Effect::SendPrompt { pane_id, text }] => {
                assert_eq!(pane_id, &o);
                assert!(
                    text.contains("git merge main") && text.contains("mimir report merge-ready")
                );
            }
            f => panic!("{f:?}"),
        }
        assert!(!r.needs_you());
        assert_eq!(
            r.log.last().unwrap().text,
            "main has moved on: the orchestrator merges it into the branch"
        );

        // merge-ready lands again with the settled message.
        let fx = ready(&mut r);
        assert_eq!(
            fx,
            vec![Effect::MergeLocal {
                title: "T".into(),
                body: "B".into()
            }]
        );
        step(
            &mut r,
            Event::Merged {
                into: "main".into(),
                commit: Some("abc1234".into()),
            },
            &cfg(),
            T0,
        );
        assert_eq!(r.stage, Stage::Done);
    }

    #[test]
    fn orchestrator_merge_failure_and_cap() {
        let mut r = local_merge_at_gate();
        let o = orch(&r);
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0,
        );
        step(&mut r, Event::BaseMoved, &cfg(), T0);
        let fx = step(
            &mut r,
            Event::Report {
                pane_id: o.clone(),
                report: Report::MergeFailed {
                    reason: "needs a product call".into(),
                },
            },
            &cfg(),
            T0,
        );
        assert!(fx.is_empty());
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert_eq!(
            r.log.last().unwrap().text,
            "merging failed: needs a product call"
        );

        // Approving again resets the count; after MAX hand-offs it gives up.
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0,
        );
        for _ in 0..MAX_MERGE_HANDOFFS {
            assert_eq!(step(&mut r, Event::BaseMoved, &cfg(), T0).len(), 1);
            step(
                &mut r,
                Event::Report {
                    pane_id: o.clone(),
                    report: Report::MergeReady { note: None },
                },
                &cfg(),
                T0,
            );
        }
        assert!(step(&mut r, Event::BaseMoved, &cfg(), T0).is_empty());
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert!(r.log.last().unwrap().text.contains("still not merged"));

        // Only the orchestrator may report it.
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0,
        );
        let rv = reviewer(&r);
        assert!(
            step(
                &mut r,
                Event::Report {
                    pane_id: rv,
                    report: Report::MergeReady { note: None }
                },
                &cfg(),
                T0
            )
            .is_empty()
        );
    }

    #[test]
    fn slot_limits() {
        // 4 task groups, 2 free slots: 2 workers, the extra groups queue onto them.
        let (mut r, _) = started();
        let c = EngineCfg {
            free_slots: 2,
            ..cfg()
        };
        let o = orch(&r);
        let tasks = vec![
            task("a", "a", Some(1)),
            task("b", "b", Some(2)),
            task("c", "c", None),
            task("a2", "a2", Some(1)),
            task("d", "d", None),
        ];
        let fx = step(
            &mut r,
            Event::Report {
                pane_id: o,
                report: Report::Plan { tasks },
            },
            &c,
            T0,
        );
        assert_eq!(r.workers.len(), 2);
        assert_eq!(spawns(&fx, Role::Worker), 2);
        // groups: [a,a2]→w1, [b]→w2, [c]→w1, [d]→w2
        assert_eq!(r.workers[0].task_ids, vec!["t1", "t4", "t3"]);
        assert_eq!(r.workers[1].task_ids, vec!["t2", "t5"]);
        assert_eq!(
            r.tasks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["t1", "t2", "t3", "t4", "t5"]
        );
        assert_eq!(r.active_workers(), 2);

        // No free slot: still one worker so the run can progress.
        let (mut r, _) = started();
        let c = EngineCfg {
            free_slots: 0,
            ..cfg()
        };
        let o = orch(&r);
        step(
            &mut r,
            Event::Report {
                pane_id: o,
                report: Report::Plan {
                    tasks: vec![task("a", "a", None), task("b", "b", None)],
                },
            },
            &c,
            T0,
        );
        assert_eq!(r.workers.len(), 1);
        assert_eq!(r.workers[0].task_ids.len(), 2);
    }

    #[test]
    fn empty_plan_escalates_and_extra_round_replans() {
        let (mut r, _) = started();
        let fx = plan(&mut r, vec![]);
        assert!(fx.is_empty());
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        let fx = step(
            &mut r,
            Event::Escalation(EscalationAction::ExtraRound),
            &cfg(),
            T0,
        );
        assert_eq!(r.stage, Stage::Plan);
        assert_eq!(prompts_to(&fx, &orch(&r)).len(), 1);
    }

    fn send(r: &mut Run, from: &str, text: &str, busy: bool) -> Vec<Effect> {
        step(
            r,
            Event::SendToOrchestrator {
                from: from.into(),
                text: text.into(),
                orchestrator_busy: busy,
            },
            &cfg(),
            T0 + 5,
        )
    }

    fn orch_idle(r: &mut Run) -> Vec<Effect> {
        let o = orch(r);
        step(
            r,
            Event::PaneIdle {
                pane_id: o,
                last_message: None,
            },
            &cfg(),
            T0 + 6,
        )
    }

    #[test]
    fn send_to_idle_orchestrator_delivers_now() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        assert_eq!(r.stage, Stage::Build);
        let fx = send(&mut r, "grafana-bot", "baseline p99 is 120ms", false);
        let p = prompts_to(&fx, &orch(&r));
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("Message from grafana-bot"));
        assert!(p[0].contains("baseline p99 is 120ms"));
        assert!(r.inbox.is_empty());
        let l = r.log.last().unwrap();
        assert_eq!(l.who, "grafana-bot");
        assert!(l.text.starts_with("→ orchestrator: baseline"));
    }

    #[test]
    fn send_to_busy_orchestrator_waits_for_its_turn() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        assert!(send(&mut r, "x", "one", true).is_empty());
        assert!(send(&mut r, "y", "two", true).is_empty());
        assert_eq!(r.inbox.len(), 2);
        assert!(
            r.log
                .iter()
                .any(|l| l.who == "x" && l.text.contains("waiting for its next turn"))
        );
        let fx = orch_idle(&mut r);
        let p = prompts_to(&fx, &orch(&r));
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("Message from x") && p[0].contains("one"));
        assert!(p[0].contains("Message from y") && p[0].contains("two"));
        assert!(r.inbox.is_empty());
        assert!(orch_idle(&mut r).is_empty());
    }

    #[test]
    fn send_while_paused_waits_for_resume() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        step(&mut r, Event::Pause, &cfg(), T0 + 2);
        assert!(send(&mut r, "x", "hello", false).is_empty());
        assert_eq!(r.inbox.len(), 1);
        assert!(prompts_to(&orch_idle(&mut r), &orch(&r)).is_empty());
        assert_eq!(r.inbox.len(), 1);
        // Resuming alone types nothing: the daemon follows up with a flush.
        let fx = step(&mut r, Event::Resume, &cfg(), T0 + 7);
        assert!(prompts_to(&fx, &orch(&r)).is_empty());
        let fx = step(
            &mut r,
            Event::FlushInbox {
                orchestrator_busy: false,
            },
            &cfg(),
            T0 + 7,
        );
        let p = prompts_to(&fx, &orch(&r));
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("hello"));
        assert!(r.inbox.is_empty());
        assert!(Event::Resume.bypasses_pause());
    }

    #[test]
    fn flush_waits_while_the_orchestrator_is_busy_or_paused() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        send(&mut r, "x", "hello", true);
        let flush = |r: &mut Run, busy| {
            step(
                r,
                Event::FlushInbox {
                    orchestrator_busy: busy,
                },
                &cfg(),
                T0 + 7,
            )
        };
        assert!(flush(&mut r, true).is_empty());
        assert_eq!(r.inbox.len(), 1);
        step(&mut r, Event::Pause, &cfg(), T0 + 8);
        assert!(flush(&mut r, false).is_empty());
        assert_eq!(r.inbox.len(), 1);
        step(&mut r, Event::Resume, &cfg(), T0 + 9);
        assert_eq!(prompts_to(&flush(&mut r, false), &orch(&r)).len(), 1);
    }

    #[test]
    fn idle_send_takes_the_backlog_along() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        send(&mut r, "x", "one", true);
        let fx = send(&mut r, "y", "two", false);
        let p = prompts_to(&fx, &orch(&r));
        assert_eq!(p.len(), 1);
        assert!(p[0].find("one").unwrap() < p[0].find("two").unwrap());
        assert!(r.inbox.is_empty());
    }

    #[test]
    fn sender_names_are_cleaned() {
        assert_eq!(clean_sender("  grafana "), "grafana");
        assert_eq!(clean_sender(""), "external");
        assert_eq!(clean_sender("you"), "external:you");
        assert_eq!(clean_sender("Mimir"), "external:Mimir");
        assert_eq!(clean_sender("worker-2"), "external:worker-2");
        assert_eq!(clean_sender("bot\nmimir"), "bot");
        assert_eq!(clean_sender("a\x1b[31mb"), "a[31mb");
        assert_eq!(clean_sender(&"x".repeat(100)).len(), 40);
        let (mut r, _) = started();
        send(&mut r, "you", "approve", true);
        assert_eq!(r.log.last().unwrap().who, "external:you");
    }

    #[test]
    fn send_to_queued_run_joins_the_initial_prompt() {
        let mut r = Run::new(
            "abcdef123456".into(),
            "p1".into(),
            "Add rate limiting".into(),
        );
        let fx = send(&mut r, "x", "extra context", false);
        assert!(fx.is_empty());
        assert_eq!(r.inbox.len(), 1);
        let fx = step(&mut r, Event::Start, &cfg(), T0);
        let prompt = fx
            .iter()
            .find_map(|e| match e {
                Effect::SpawnPane {
                    role: Role::Orchestrator,
                    prompt,
                    ..
                } => Some(prompt.clone()),
                _ => None,
            })
            .unwrap();
        assert!(prompt.contains("Add rate limiting") && prompt.contains("extra context"));
        assert!(r.inbox.is_empty());
        assert!(r.log.iter().any(|l| l.text.contains("delivered 1 waiting")));
    }

    #[test]
    fn send_at_a_review_halt_gate_delivers() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        r.set_stage(Stage::Gate, T0 + 3);
        r.review_halt = Some(ReviewHalt::BudgetReached);
        let fx = send(&mut r, "x", "please also do Y", false);
        assert_eq!(prompts_to(&fx, &orch(&r)).len(), 1);
        assert!(r.inbox.is_empty());
    }

    #[test]
    fn check_send_rejects_closed_runs() {
        let (mut r, _) = started();
        assert!(check_send(&r).is_ok());
        // A landed run takes messages until it is archived.
        r.stage = Stage::Done;
        assert!(check_send(&r).is_ok());
        for st in [Stage::Failed, Stage::Discarded] {
            r.stage = st;
            let e = check_send(&r).unwrap_err();
            assert!(
                e.contains("r-abcd") && e.contains("no longer takes messages"),
                "{e}"
            );
        }
        r.stage = Stage::Done;
        r.archived = true;
        let e = check_send(&r).unwrap_err();
        assert!(e.contains("r-abcd is archived"), "{e}");
    }

    #[test]
    fn finishing_drops_waiting_messages() {
        let (mut r, _) = started();
        send(&mut r, "x", "late", true);
        assert_eq!(r.inbox.len(), 1);
        step(&mut r, Event::Abort, &cfg(), T0 + 8);
        assert!(r.inbox.is_empty());
        assert!(
            r.log
                .iter()
                .any(|l| l.text.contains("1 waiting message(s) dropped"))
        );
    }

    #[test]
    fn pause_holds_agent_effects() {
        let (mut r, _) = started();
        step(&mut r, Event::Pause, &cfg(), T0);
        assert!(r.paused);
        assert_eq!(r.label(), "paused");
        let o = orch(&r);
        let ev = Event::Report {
            pane_id: o.clone(),
            report: Report::Plan {
                tasks: vec![task("a", "a", None)],
            },
        };
        let fx = step(&mut r, ev.clone(), &cfg(), T0);
        let (now, held) = split_paused(&r, &ev, fx);
        assert!(now.is_empty());
        assert_eq!(held.len(), 1);
        // Direct messages still go through.
        let ev = Event::MessageAgent {
            pane_id: o,
            text: "hi".into(),
        };
        let fx = step(&mut r, ev.clone(), &cfg(), T0);
        let (now, held) = split_paused(&r, &ev, fx);
        assert_eq!(now.len(), 1);
        assert!(held.is_empty());
        step(&mut r, Event::Resume, &cfg(), T0);
        assert!(!r.paused);
        // Abort kills everything and unpauses.
        step(&mut r, Event::Pause, &cfg(), T0);
        let fx = step(&mut r, Event::Abort, &cfg(), T0);
        assert_eq!(r.stage, Stage::Failed);
        assert!(!r.paused);
        assert_eq!(kills(&fx).len(), 2);
    }

    #[test]
    fn stalled_worker_needs_you_until_it_reports() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        let w = r.workers[0].pane_id.clone();
        step(
            &mut r,
            Event::PaneIdle {
                pane_id: w.clone(),
                last_message: None,
            },
            &cfg(),
            T0,
        );
        assert_eq!(r.workers[0].status, WorkerStatus::Stalled);
        assert!(r.needs_you());
        report(
            &mut r,
            &w,
            Report::Progress {
                pct: 10,
                note: "back".into(),
            },
        );
        assert_eq!(r.workers[0].status, WorkerStatus::Working);
        assert!(!r.needs_you());
        // Idle after done is fine.
        report(
            &mut r,
            &w,
            Report::Done {
                summary: "ok".into(),
            },
        );
        step(
            &mut r,
            Event::PaneIdle {
                pane_id: w,
                last_message: None,
            },
            &cfg(),
            T0,
        );
        assert_eq!(r.workers[0].status, WorkerStatus::Done);
    }

    #[test]
    fn worker_timestamps() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        let w = r.workers[0].pane_id.clone();
        assert_eq!(r.workers[0].started_at, T0 + 1);
        assert_eq!(r.workers[0].finished_at, None);
        let done = |r: &mut Run, at: u64| {
            step(
                r,
                Event::Report {
                    pane_id: w.clone(),
                    report: Report::Done {
                        summary: "ok".into(),
                    },
                },
                &cfg(),
                at,
            )
        };
        done(&mut r, T0 + 50);
        assert_eq!(r.workers[0].finished_at, Some(T0 + 50));
        // Reporting progress again (more work) clears it.
        report(
            &mut r,
            &w,
            Report::Progress {
                pct: 90,
                note: "one more thing".into(),
            },
        );
        assert_eq!(r.workers[0].finished_at, None);
        assert_eq!(r.workers[0].started_at, T0 + 1);
    }

    #[test]
    fn wrong_role_reports_are_ignored() {
        let (mut r, _) = started();
        let o = orch(&r);
        let fx = report(&mut r, &o, Report::Approve { note: None });
        assert!(fx.is_empty());
        assert!(
            r.log
                .last()
                .unwrap()
                .text
                .contains("only the reviewer sends `approve` reports")
        );
        let fx = report(
            &mut r,
            "stranger",
            Report::Done {
                summary: String::new(),
            },
        );
        assert!(fx.is_empty());
    }

    #[test]
    fn full_review_from_gate() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        let fx = step(&mut r, Event::FullReview, &cfg(), T0);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 2);
        assert_eq!(r.blocker, None);
        assert!(prompts_to(&fx, &rv)[0].contains("whole diff"));
    }

    /// Start a skip-review run → plan with two workers → all done → straight to the gate.
    fn skip_review_at_gate() -> (Run, Vec<Effect>) {
        let mut r = Run::new(
            "abcdef123456".into(),
            "p1".into(),
            "Add rate limiting".into(),
        );
        r.skip_review = true;
        step(&mut r, Event::Start, &cfg(), T0);
        let o = orch(&r);
        report(
            &mut r,
            &o,
            Report::Context {
                title: Some("Rate limit".into()),
                figured_out: vec![],
                invariants: vec![],
            },
        );
        plan(
            &mut r,
            vec![
                task("limiter", "src/limit.rs", Some(1)),
                task("config", "src/config.rs", Some(2)),
            ],
        );
        let fx = done_all(&mut r);
        (r, fx)
    }

    #[test]
    fn skip_review_goes_straight_to_gate() {
        let (r, fx) = skip_review_at_gate();
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert_eq!(r.review_round, 0);
        assert_eq!(r.reviewer_pane, None);
        assert_eq!(spawns(&fx, Role::Reviewer), 0);
        assert!(fx.contains(&Effect::RunChecks));
        assert!(r.log.iter().any(|l| l.text.contains("review skipped")));
        let rc = r
            .checks
            .iter()
            .find(|c| c.kind == CheckKind::ReviewerApproval)
            .unwrap();
        assert_eq!(rc.state, CheckState::Warn);
        assert_eq!(rc.detail, "review skipped");
    }

    #[test]
    fn skip_review_send_back_returns_to_gate() {
        let (mut r, _) = skip_review_at_gate();
        step(
            &mut r,
            Event::Gate(GateAction::SendBack {
                note: "rename the flag".into(),
            }),
            &cfg(),
            T0 + 2,
        );
        assert_eq!(r.stage, Stage::Build);
        let fx = done_all(&mut r);
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_round, 0);
        assert_eq!(spawns(&fx, Role::Reviewer), 0);
        let rc = r
            .checks
            .iter()
            .find(|c| c.kind == CheckKind::ReviewerApproval)
            .unwrap();
        assert_eq!(rc.detail, "review skipped");
    }

    #[test]
    fn skip_review_full_review_from_gate() {
        let (mut r, _) = skip_review_at_gate();
        let fx = step(&mut r, Event::FullReview, &cfg(), T0 + 2);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 1);
        assert_eq!(spawns(&fx, Role::Reviewer), 1);
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        let rc = r
            .checks
            .iter()
            .find(|c| c.kind == CheckKind::ReviewerApproval)
            .unwrap();
        assert_eq!(rc.state, CheckState::Pass);
    }

    #[test]
    fn skip_review_after_manual_review_stays_off() {
        let (mut r, _) = skip_review_at_gate();
        step(&mut r, Event::FullReview, &cfg(), T0 + 2);
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("w1", "missing test")],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        // Review is still off: after the fixes the run goes to the gate, not round 2.
        let w1 = r.workers[0].pane_id.clone();
        let fx = report(
            &mut r,
            &w1,
            Report::Done {
                summary: "fixed".into(),
            },
        );
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_round, 1);
        assert!(prompts_to(&fx, &rv).is_empty());
    }

    fn set_opts(r: &mut Run, skip_review: Option<bool>, target: Option<Target>) {
        step(
            r,
            Event::SetOptions {
                skip_review,
                approve_findings: None,
                target,
            },
            &cfg(),
            T0 + 5,
        );
    }

    fn findings_to_build(r: &mut Run) -> Id {
        let rv = reviewer(r);
        report(
            r,
            &rv,
            Report::Findings {
                items: vec![blocking("w1", "missing test")],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        r.workers[0].pane_id.clone()
    }

    #[test]
    fn review_off_after_round_goes_to_gate() {
        let mut r = to_review();
        let w1 = findings_to_build(&mut r);
        set_opts(&mut r, Some(true), None);
        assert!(r.skip_review);
        assert!(r.log.iter().any(|l| l.text == "turned review off"));
        let fx = report(
            &mut r,
            &w1,
            Report::Done {
                summary: "x".into(),
            },
        );
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_round, 1);
        assert!(fx.contains(&Effect::RunChecks));
        let rc = r
            .checks
            .iter()
            .find(|c| c.kind == CheckKind::ReviewerApproval)
            .unwrap();
        assert_eq!(rc.detail, "review turned off");
    }

    #[test]
    fn review_off_while_reviewing_still_routes_findings() {
        let mut r = to_review();
        set_opts(&mut r, Some(true), None);
        assert_eq!(r.stage, Stage::Review);
        let w1 = findings_to_build(&mut r);
        report(
            &mut r,
            &w1,
            Report::Done {
                summary: "x".into(),
            },
        );
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_round, 1);
    }

    #[test]
    fn review_back_on_enters_review() {
        let mut r = to_review();
        let w1 = findings_to_build(&mut r);
        set_opts(&mut r, Some(true), None);
        set_opts(&mut r, Some(false), None);
        assert!(!r.skip_review);
        report(
            &mut r,
            &w1,
            Report::Done {
                summary: "x".into(),
            },
        );
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 2);
    }

    #[test]
    fn unchanged_options_do_not_log() {
        let mut r = to_review();
        let n = r.log.len();
        let t = r.target;
        set_opts(&mut r, Some(false), Some(t));
        assert_eq!(r.log.len(), n);
    }

    #[test]
    fn target_change_at_gate_updates_text() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.target, Target::Pr);
        set_opts(&mut r, None, Some(Target::LocalMerge));
        assert_eq!(r.target, Target::LocalMerge);
        assert!(r.log.iter().any(|l| l.text.starts_with("merge plan:")));
        assert!(
            r.log
                .last()
                .unwrap()
                .text
                .starts_with("ready to merge into")
        );
    }

    #[test]
    fn target_change_rejected_in_place_and_while_landing() {
        let mut r = local_merge_at_gate();
        r.in_place = true;
        set_opts(&mut r, None, Some(Target::Pr));
        assert_eq!(r.target, Target::LocalMerge);
        assert!(r.log.last().unwrap().text.contains("project folder"));

        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "t".into(),
                body: "b".into(),
            }),
            &cfg(),
            T0 + 3,
        );
        assert_eq!(r.blocker, None);
        set_opts(&mut r, None, Some(Target::LocalMerge));
        assert_eq!(r.target, Target::Pr);
        assert!(r.log.last().unwrap().text.contains("landing has started"));
    }

    fn follow_up_tasks() -> Vec<PlannedTask> {
        vec![
            task("fix crash", "src/crash.rs", Some(1)),
            task("crash test", "tests/crash.rs", Some(1)),
            task("docs", "README.md", Some(2)),
        ]
    }

    #[test]
    fn check_report_matrix() {
        let mut r = to_review();
        let o = orch(&r);
        let rv = reviewer(&r);
        let w1 = r.workers[0].pane_id.clone();
        let plan = Report::Plan {
            tasks: follow_up_tasks(),
        };
        let ok = check_report(&r, &o, &plan).unwrap();
        assert!(ok.contains("follow-up plan with 3 task(s)") && ok.contains("r-abcd"));
        let err = check_report(&r, &o, &Report::Plan { tasks: vec![] }).unwrap_err();
        assert!(err.contains("at least one task"));
        let err = check_report(&r, &o, &Report::Ask { questions: vec![] }).unwrap_err();
        assert!(err.contains("run r-abcd is in Review") && err.contains("ask the user"));
        let err = check_report(&r, &w1, &Report::Findings { items: vec![] }).unwrap_err();
        assert!(err.contains("only the reviewer sends `findings`"));
        assert!(check_report(&r, &rv, &Report::Findings { items: vec![] }).is_ok());
        assert!(
            check_report(
                &r,
                &w1,
                &Report::Done {
                    summary: "x".into()
                }
            )
            .is_ok()
        );
        let err = check_report(&r, &o, &Report::MergeReady { note: None }).unwrap_err();
        assert!(err.contains("not being merged"));
        assert!(check_report(&r, "stranger", &Report::Log { text: "x".into() }).is_err());
        assert!(
            check_report(
                &r,
                &o,
                &Report::Context {
                    title: None,
                    figured_out: vec![],
                    invariants: vec![],
                }
            )
            .is_ok()
        );

        // Gate: workers are stopped.
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        let err = check_report(
            &r,
            &w1,
            &Report::Progress {
                pct: 1,
                note: "x".into(),
            },
        )
        .unwrap_err();
        assert!(err.contains("worker-1 was stopped") && err.contains("is at the gate"));
        assert!(check_report(&r, &o, &plan).is_ok());
        let err = check_report(&r, &rv, &Report::Approve { note: None }).unwrap_err();
        assert!(err.contains("only accepted during a review round"));

        // Finished: only log lines.
        step(&mut r, Event::Abort, &cfg(), T0 + 2);
        let err = check_report(&r, &o, &plan).unwrap_err();
        assert!(err.contains("run r-abcd has failed") && err.contains("new run"));
        assert!(check_report(&r, &o, &Report::Log { text: "x".into() }).is_ok());
    }

    #[test]
    fn check_report_rejects_plan_while_merging() {
        let mut r = local_merge_at_gate();
        let o = orch(&r);
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0,
        );
        let err = check_report(
            &r,
            &o,
            &Report::Plan {
                tasks: follow_up_tasks(),
            },
        )
        .unwrap_err();
        assert!(err.contains("merged into main"));
        assert!(check_report(&r, &o, &Report::MergeReady { note: None }).is_ok());
    }

    #[test]
    fn plan_in_review_waits_for_the_user() {
        let mut r = to_review();
        let fx = plan(&mut r, follow_up_tasks());
        assert!(fx.is_empty());
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.blocker, None);
        assert_eq!(r.pending_plan.as_ref().unwrap().tasks.len(), 3);
        assert!(r.needs_you());
        assert!(r.log.last().unwrap().text.contains("follow-up round"));
        // A later plan replaces it.
        plan(&mut r, vec![task("only", "a.rs", None)]);
        assert_eq!(r.pending_plan.as_ref().unwrap().tasks.len(), 1);
        // Asking outside planning is rejected and logged.
        let o = orch(&r);
        let fx = report(&mut r, &o, Report::Ask { questions: vec![] });
        assert!(fx.is_empty());
        assert!(r.log.last().unwrap().text.contains("is in Review"));
    }

    #[test]
    fn follow_up_reuses_finished_workers() {
        let mut r = to_review();
        let rv = reviewer(&r);
        let o = orch(&r);
        let old: Vec<Id> = r.workers.iter().map(|w| w.pane_id.clone()).collect();
        let mut tasks = follow_up_tasks();
        tasks[1].model = Some("opus".into());
        tasks[2].model = Some("haiku".into());
        plan(&mut r, tasks);
        let fx = step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 2);
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.pending_plan, None);
        assert_eq!(r.round_base, 1);
        // Only the reviewer is stopped; the workers get the new tasks in their own panes.
        assert_eq!(kills(&fx), vec![rv.clone()]);
        assert_eq!(spawns(&fx, Role::Worker), 0);
        let ids: Vec<&str> = r.workers.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["w1", "w2"]);
        let panes: Vec<Id> = r.workers.iter().map(|w| w.pane_id.clone()).collect();
        assert_eq!(panes, old);
        let tids: Vec<&str> = r.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(tids, ["t1", "t2", "t3", "t4", "t5"]);
        assert_eq!(r.workers[0].task_ids, ["t1", "t3", "t4"]);
        assert_eq!(r.workers[1].task_ids, ["t2", "t5"]);
        assert_eq!(r.tasks[4].worker.as_deref(), Some("w2"));
        for w in &r.workers {
            assert_eq!(w.status, WorkerStatus::Starting);
            assert_eq!((w.progress, w.note.as_str()), (0, ""));
            assert_eq!((w.started_at, w.finished_at), (T0 + 2, None));
        }
        assert_eq!(r.workers[0].model.as_deref(), Some("opus"));
        assert_eq!(r.workers[1].model.as_deref(), Some("haiku"));
        let p = prompts_to(&fx, &old[0]);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("fix crash") && p[0].contains("new follow-up task"));
        assert!(!p[0].contains("- limiter"));
        let o_prompts = prompts_to(&fx, &o);
        assert_eq!(o_prompts.len(), 1);
        assert!(o_prompts[0].contains("worker-1, worker-2"));
        assert!(r.log.iter().any(|l| l.text
            == "follow-up round: 3 task(s) on 2 worker(s) (worker-1 opus, worker-2 haiku); \
                reusing worker-1, worker-2"));

        // The workers finish: review again, round 1 of the follow-up.
        let fx = done_all(&mut r);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 2);
        assert!(prompts_to(&fx, &rv)[0].starts_with("Review round 1/3"));
    }

    #[test]
    fn follow_up_reuses_the_lowest_free_worker() {
        let mut r = to_review();
        let old: Vec<Id> = r.workers.iter().map(|w| w.pane_id.clone()).collect();
        // No worker-5: the task goes to worker-1; worker-2 got nothing and is stopped.
        plan(&mut r, vec![task("x", "x.rs", Some(5))]);
        let fx = step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 2);
        assert_eq!(r.workers.len(), 2);
        assert_eq!(r.workers[0].task_ids, ["t1", "t3"]);
        assert_eq!(r.workers[0].status, WorkerStatus::Starting);
        assert_eq!(r.workers[1].status, WorkerStatus::Stopped);
        let k = kills(&fx);
        assert!(k.contains(&old[1]) && !k.contains(&old[0]));
        assert_eq!(prompts_to(&fx, &old[0]).len(), 1);
        // A number naming a finished worker picks it over the lowest one.
        let w1 = old[0].clone();
        report(
            &mut r,
            &w1,
            Report::Done {
                summary: "x".into(),
            },
        );
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        plan(&mut r, vec![task("y", "y.rs", Some(2))]);
        let fx = step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 3);
        assert_eq!(r.workers.len(), 2);
        assert_eq!(r.workers[1].task_ids, ["t2", "t4"]);
        assert_eq!(r.workers[1].status, WorkerStatus::Starting);
        assert_eq!(r.workers[0].status, WorkerStatus::Stopped);
        assert_eq!(spawns(&fx, Role::Worker), 0);
        assert!(kills(&fx).is_empty());
        assert_eq!(prompts_to(&fx, &old[1]).len(), 1);
    }

    #[test]
    fn follow_up_keeps_working_workers() {
        let (mut r, _) = started();
        plan(
            &mut r,
            vec![task("a", "a.rs", Some(1)), task("b", "b.rs", Some(2))],
        );
        let w1 = r.workers[0].pane_id.clone();
        report(
            &mut r,
            &w1,
            Report::Done {
                summary: "a".into(),
            },
        );
        // worker-2 is still working: it isn't reused, so the second group gets a new
        // worker-3 even though it asks for worker-2.
        plan(
            &mut r,
            vec![task("c", "c.rs", None), task("d", "d.rs", Some(2))],
        );
        let fx = step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 2);
        assert!(kills(&fx).is_empty());
        assert_eq!(r.workers.len(), 3);
        assert_eq!(r.workers[0].task_ids, ["t1", "t3"]);
        assert_eq!(r.workers[1].task_ids, ["t2"]);
        assert_eq!(r.workers[2].id, "w3");
        assert_eq!(r.workers[2].task_ids, ["t4"]);
        assert_eq!(spawns(&fx, Role::Worker), 1);
        assert_eq!(prompts_to(&fx, &w1).len(), 1);
        for p in [w1, r.workers[2].pane_id.clone()] {
            report(
                &mut r,
                &p,
                Report::Done {
                    summary: "c".into(),
                },
            );
        }
        // Not enough: worker-2 still works.
        assert_eq!(r.stage, Stage::Build);
        let w2 = r.workers[1].pane_id.clone();
        report(
            &mut r,
            &w2,
            Report::Done {
                summary: "b".into(),
            },
        );
        assert_eq!(r.stage, Stage::Review);
    }

    #[test]
    fn follow_up_reject_tells_the_orchestrator() {
        let mut r = to_review();
        let o = orch(&r);
        plan(&mut r, follow_up_tasks());
        let fx = step(&mut r, Event::FollowUp { accept: false }, &cfg(), T0 + 2);
        assert_eq!(r.pending_plan, None);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.workers.len(), 2);
        assert!(prompts_to(&fx, &o)[0].contains("declined"));
        assert_eq!(r.log.last().unwrap().who, "you");
        // Nothing pending: ignored.
        let fx = step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 3);
        assert!(fx.is_empty());
        assert!(r.log.last().unwrap().text.contains("no follow-up plan"));
    }

    #[test]
    fn follow_up_from_the_gate_reaches_review() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        r.pr_draft = PrDraft {
            title: "old".into(),
            body: "old".into(),
        };
        plan(&mut r, follow_up_tasks());
        assert!(r.needs_you());
        assert_eq!(r.label(), "needs you");
        let fx = step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 2);
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.blocker, None);
        assert!(r.checks.is_empty());
        assert!(!r.reviewer_approved);
        assert_eq!(r.pr_draft, PrDraft::default());
        // Workers were already stopped at the gate: nothing to kill; they resume.
        assert!(kills(&fx).is_empty());
        assert_eq!(r.workers.len(), 2);
        assert_eq!(spawns(&fx, Role::Worker), 0);
        let new: Vec<Id> = r.workers.iter().map(|w| w.pane_id.clone()).collect();
        assert!(new.iter().all(|p| prompts_to(&fx, p).len() == 1));
        for p in new {
            report(
                &mut r,
                &p,
                Report::Done {
                    summary: "ok".into(),
                },
            );
        }
        assert_eq!(r.stage, Stage::Review);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
    }

    #[test]
    fn follow_up_restarts_the_escalation_budget() {
        let mut r = to_review();
        let rv = reviewer(&r);
        // Use up the budget: three rounds with blocking findings → the gate.
        for i in 0..3 {
            report(
                &mut r,
                &rv,
                Report::Findings {
                    items: vec![blocking("worker-1", &format!("bug {i}"))],
                },
            );
            if r.blocker == Some(Blocker::Gate) {
                break;
            }
            done_all(&mut r);
        }
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert_eq!(r.review_halt, Some(ReviewHalt::BudgetReached));
        assert_eq!(r.review_round, 3);
        plan(&mut r, vec![task("fix", "src/limit.rs", None)]);
        step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 2);
        assert_eq!(r.round_base, 3);
        assert_eq!(r.review_halt, None);
        // worker-1 takes the task; worker-2 is stopped.
        let w = r.workers[0].pane_id.clone();
        report(
            &mut r,
            &w,
            Report::Done {
                summary: "ok".into(),
            },
        );
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.review_round, 4);
        // Round 1 of the follow-up: blocking findings go back to the workers, no escalation.
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "still")],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.blocker, None);
    }

    #[test]
    fn no_follow_up_while_the_pr_is_created() {
        let mut r = to_review();
        let rv = reviewer(&r);
        let o = orch(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        // Proposed at the gate, then the user approves the PR before confirming it.
        plan(&mut r, follow_up_tasks());
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0 + 2,
        );
        assert_eq!(r.blocker, None);
        let err = check_report(
            &r,
            &o,
            &Report::Plan {
                tasks: follow_up_tasks(),
            },
        )
        .unwrap_err();
        assert!(err.contains("the PR is being created"), "{err}");
        let fx = step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 3);
        assert!(fx.is_empty());
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.workers.len(), 2);
        assert!(
            r.log
                .last()
                .unwrap()
                .text
                .contains("the PR is being created")
        );
    }

    #[test]
    fn log_reports_on_a_finished_run_are_kept() {
        let mut r = to_review();
        let o = orch(&r);
        step(&mut r, Event::Abort, &cfg(), T0 + 2);
        assert!(check_report(&r, &o, &Report::Log { text: "bye".into() }).is_ok());
        report(&mut r, &o, Report::Log { text: "bye".into() });
        let last = r.log.last().unwrap();
        assert_eq!(
            (last.who.as_str(), last.text.as_str()),
            ("orchestrator", "bye")
        );
    }

    fn ask(r: &mut Run, pane: &str, kind: AskKind, text: &str) -> Vec<Effect> {
        step(
            r,
            Event::AgentAsked {
                pane_id: pane.into(),
                kind,
                text: text.into(),
                options: vec!["a".into(), "b".into()],
            },
            &cfg(),
            T0 + 5,
        )
    }

    #[test]
    fn agent_asked_and_resumed() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        let w = r.workers[0].pane_id.clone();
        assert!(!r.needs_you());
        // Unknown panes are ignored.
        ask(&mut r, "nope", AskKind::Dialog, "x?");
        assert!(r.agent_questions.is_empty());
        ask(&mut r, &w, AskKind::Dialog, "Which table?");
        assert!(r.needs_you());
        let q = r.agent_question(&w).unwrap();
        assert_eq!(
            (q.kind, q.text.as_str(), q.options.len(), q.at),
            (AskKind::Dialog, "Which table?", 2, T0 + 5)
        );
        assert_eq!(r.log.last().unwrap().text, "worker-1 asks: Which table?");
        // Same question again: not logged twice. A new one replaces it.
        let n = r.log.len();
        ask(&mut r, &w, AskKind::Dialog, "Which table?");
        assert_eq!(r.log.len(), n);
        ask(
            &mut r,
            &w,
            AskKind::Permission,
            "Claude needs your permission to use Bash",
        );
        assert_eq!(r.agent_questions.len(), 1);
        assert_eq!(r.agent_question(&w).unwrap().kind, AskKind::Permission);
        assert_eq!(
            r.log.last().unwrap().text,
            "worker-1 is waiting at a prompt in its pane: Claude needs your permission to use Bash"
        );
        step(
            &mut r,
            Event::AgentResumed { pane_id: w.clone() },
            &cfg(),
            T0,
        );
        assert!(r.agent_questions.is_empty());
        assert!(!r.needs_you());
        // Finished runs ask nothing.
        ask(&mut r, &w, AskKind::Dialog, "x?");
        step(&mut r, Event::Abort, &cfg(), T0);
        assert!(r.agent_questions.is_empty());
        ask(&mut r, &w, AskKind::Dialog, "y?");
        assert!(r.agent_questions.is_empty());
    }

    #[test]
    fn stalled_worker_keeps_its_last_message() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None), task("b", "b", None)]);
        let w = r.workers[0].pane_id.clone();
        let idle = |r: &mut Run, pane: &str, msg: Option<&str>| {
            step(
                r,
                Event::PaneIdle {
                    pane_id: pane.into(),
                    last_message: msg.map(Into::into),
                },
                &cfg(),
                T0 + 9,
            )
        };
        idle(&mut r, &w, Some("  Should I use A or B?\n"));
        assert_eq!(r.workers[0].status, WorkerStatus::Stalled);
        let q = r.agent_question(&w).unwrap();
        assert_eq!(
            (q.kind, q.text.as_str()),
            (AskKind::Stopped, "Should I use A or B?")
        );
        // A newer message replaces it; an empty one doesn't.
        idle(&mut r, &w, Some("Still: A or B?"));
        assert_eq!(r.agent_question(&w).unwrap().text, "Still: A or B?");
        idle(&mut r, &w, Some("   "));
        assert_eq!(r.agent_question(&w).unwrap().text, "Still: A or B?");
        // A report drops it.
        report(
            &mut r,
            &w,
            Report::Progress {
                pct: 5,
                note: "ok".into(),
            },
        );
        assert!(r.agent_question(&w).is_none());
        // An open dialog is left alone when the agent goes idle.
        ask(&mut r, &w, AskKind::Dialog, "Which?");
        idle(&mut r, &w, Some("something else"));
        assert_eq!(r.agent_question(&w).unwrap().kind, AskKind::Dialog);
        // The orchestrator going idle raises nothing.
        let o = orch(&r);
        idle(&mut r, &o, Some("Waiting for workers."));
        assert!(r.agent_question(&o).is_none());
        // A message drops a Stopped question but not a dialog.
        let w2 = r.workers[1].pane_id.clone();
        idle(&mut r, &w2, Some("Need input?"));
        step(
            &mut r,
            Event::MessageAgent {
                pane_id: w2.clone(),
                text: "go on".into(),
            },
            &cfg(),
            T0,
        );
        assert!(r.agent_question(&w2).is_none());
        assert_eq!(r.workers[1].status, WorkerStatus::Working);
        step(
            &mut r,
            Event::MessageAgent {
                pane_id: w.clone(),
                text: "hi".into(),
            },
            &cfg(),
            T0,
        );
        assert!(r.agent_question(&w).is_some());
    }

    #[test]
    fn message_tail_cuts_long_messages() {
        assert_eq!(message_tail("  hi  "), "hi");
        let para = "x".repeat(500);
        let long = format!("{para}\n\n{para}\n\nWhich one?");
        let t = message_tail(&long);
        assert!(t.starts_with('…'));
        assert!(t.ends_with("Which one?"));
        assert_eq!(t, format!("…{para}\n\nWhich one?"));
        // No boundary: the last 800 chars.
        let t = message_tail(&"é".repeat(1000));
        assert_eq!(t.chars().count(), 801);
    }

    #[test]
    fn answer_agent() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        let w = r.workers[0].pane_id.clone();
        let answer = |r: &mut Run, text: &str| {
            step(
                r,
                Event::AnswerAgent {
                    pane_id: w.clone(),
                    text: text.into(),
                },
                &cfg(),
                T0,
            )
        };
        // Permission prompts are answered in the pane only.
        ask(&mut r, &w, AskKind::Permission, "permission to use Bash");
        assert!(answer(&mut r, "yes").is_empty());
        assert!(r.agent_question(&w).is_some());
        assert!(r.log.last().unwrap().text.contains("answer it in its pane"));
        // A dialog is answered in place.
        ask(&mut r, &w, AskKind::Dialog, "Which table?");
        let fx = answer(&mut r, "users");
        assert_eq!(
            fx,
            vec![Effect::AnswerDialog {
                pane_id: w.clone(),
                text: "users".into()
            }]
        );
        assert!(r.agent_questions.is_empty());
        assert_eq!(r.log.last().unwrap().who, YOU);
        assert_eq!(r.log.last().unwrap().text, "→ worker-1: users");
        // A stopped worker gets a prompt and works again.
        step(
            &mut r,
            Event::PaneIdle {
                pane_id: w.clone(),
                last_message: Some("A or B?".into()),
            },
            &cfg(),
            T0,
        );
        assert_eq!(r.workers[0].status, WorkerStatus::Stalled);
        let fx = answer(&mut r, "B");
        assert_eq!(
            prompts_to(&fx, &w),
            vec!["The user answered your question: B".to_string()]
        );
        assert_eq!(r.workers[0].status, WorkerStatus::Working);
        assert!(!r.needs_you());
        // No question: a plain message.
        let fx = answer(&mut r, "carry on");
        assert_eq!(prompts_to(&fx, &w), vec!["carry on".to_string()]);
        // Not a run pane.
        let fx = step(
            &mut r,
            Event::AnswerAgent {
                pane_id: "nope".into(),
                text: "x".into(),
            },
            &cfg(),
            T0,
        );
        assert!(fx.is_empty());
        // Answers go through while paused.
        step(&mut r, Event::Pause, &cfg(), T0);
        ask(&mut r, &w, AskKind::Dialog, "Which?");
        let ev = Event::AnswerAgent {
            pane_id: w.clone(),
            text: "x".into(),
        };
        let fx = step(&mut r, ev.clone(), &cfg(), T0);
        let (now, held) = split_paused(&r, &ev, fx);
        assert_eq!(now.len(), 1);
        assert!(held.is_empty());
        // ...but an AnswerDialog from another event would be held.
        assert!(
            Effect::AnswerDialog {
                pane_id: w.clone(),
                text: "x".into()
            }
            .drives_agents()
        );
    }

    #[test]
    fn killed_panes_drop_their_questions() {
        let (mut r, _) = started();
        plan(&mut r, vec![task("a", "a", None)]);
        let w = r.workers[0].pane_id.clone();
        ask(&mut r, &w, AskKind::Dialog, "Which?");
        report(
            &mut r,
            &w,
            Report::Done {
                summary: "ok".into(),
            },
        );
        assert!(r.agent_questions.is_empty());
        let o = orch(&r);
        ask(&mut r, &o, AskKind::Permission, "perm");
        step(&mut r, Event::Abort, &cfg(), T0);
        assert!(r.agent_questions.is_empty());
    }

    // ---- syna reviewer ----

    fn syna_reviews(fx: &[Effect]) -> Vec<(u8, String)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::SynaReview {
                    round,
                    instructions,
                } => Some((*round, instructions.clone())),
                _ => None,
            })
            .collect()
    }

    /// Like `to_review`, but syna reviews; returns the effects of entering review.
    fn to_syna_review() -> (Run, Vec<Effect>) {
        let (mut r, _) = started();
        r.reviewer = RunReviewer::Syna;
        plan(
            &mut r,
            vec![
                task("limiter", "src/limit.rs", Some(1)),
                task("config", "src/config.rs", Some(2)),
            ],
        );
        let fx = done_all(&mut r);
        assert_eq!(r.stage, Stage::Review);
        (r, fx)
    }

    fn ev(r: &mut Run, e: Event) -> Vec<Effect> {
        step(r, e, &cfg(), T0 + 2)
    }

    fn submitted(r: &mut Run, round: u8, iteration: u32) {
        ev(
            r,
            Event::SynaSubmitted {
                round,
                review_id: "r-1".into(),
                iteration,
            },
        );
    }

    fn syna_finding(sev: Severity, file: &str, text: &str) -> ReportFinding {
        ReportFinding {
            severity: sev,
            worker: None,
            file: Some(file.into()),
            line: Some(1),
            text: text.into(),
            level: None,
        }
    }

    #[test]
    fn unarmed_builtin_verdicts_still_finish_the_activity() {
        // Approve.
        let mut r = to_review();
        assert!(!r.reviewer_activity.armed);
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        assert!(r.reviewer_activity.verdict);
        assert_eq!(r.reviewer_activity.finished_at, Some(T0 + 1));
        // Findings with a blocker send the run back to build.
        let mut r = to_review();
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("w1", "bug")],
            },
        );
        assert!(r.reviewer_activity.verdict);
        assert_eq!(r.reviewer_activity.finished_at, Some(T0 + 1));
    }

    #[test]
    fn syna_progress_for_dead_round_is_not_recorded() {
        let (mut r, _fx) = to_syna_review();
        let a = &r.reviewer_activity;
        assert_eq!((a.round, a.started_at, a.steps), (1, T0 + 1, 0));
        assert!(a.recent.is_empty() && a.finished_at.is_none());
        r.syna.error = Some("boom".into());
        ev(
            &mut r,
            Event::SynaProgress {
                line: "stale".into(),
            },
        );
        assert_eq!(r.reviewer_activity.steps, 0);
    }

    #[test]
    fn syna_happy_path() {
        let (mut r, fx) = to_syna_review();
        assert_eq!(spawns(&fx, Role::Reviewer), 0);
        assert!(r.reviewer_pane.is_none());
        let sr = syna_reviews(&fx);
        assert_eq!(sr.len(), 1);
        assert_eq!(sr[0].0, 1);
        assert!(sr[0].1.contains("Add rate limiting"));
        assert_eq!(r.syna.round, 1);
        assert_eq!(r.syna.status, "submitting");
        submitted(&mut r, 1, 1);
        assert_eq!(r.syna.review_id.as_deref(), Some("r-1"));
        assert_eq!(r.syna.iteration, Some(1));
        ev(
            &mut r,
            Event::SynaProgress {
                line: "[Claude-A] Read src/limit.rs".into(),
            },
        );
        assert_eq!(r.syna.status, "[Claude-A] Read src/limit.rs");
        let a = &r.reviewer_activity;
        assert_eq!((a.round, a.steps, a.finished_at), (1, 1, None));
        assert_eq!(a.recent, ["[Claude-A] Read src/limit.rs"]);
        // Progress only updates the status line; the log keeps milestones.
        let logged = r.log.len();
        ev(
            &mut r,
            Event::SynaProgress {
                line: "[Claude-B] Grep unwrap".into(),
            },
        );
        assert_eq!(r.log.len(), logged);
        assert!(!r.log.iter().any(|l| l.text.contains("Read src/limit.rs")));
        assert!(
            r.log
                .iter()
                .any(|l| l.who == "syna" && l.text.contains("iteration 1"))
        );
        ev(
            &mut r,
            Event::SynaDone {
                round: 1,
                verdict: "APPROVE_WITH_COMMENTS".into(),
                findings: vec![syna_finding(Severity::Nit, "src/config.rs", "B1 naming")],
            },
        );
        assert_eq!(r.stage, Stage::Gate);
        assert!(r.reviewer_approved);
        assert_eq!(r.reviewer_activity.finished_at, Some(T0 + 2));
        assert_eq!(r.reviewer_activity.steps, 2);
        // Late progress after the verdict is ignored.
        ev(
            &mut r,
            Event::SynaProgress {
                line: "late".into(),
            },
        );
        assert_eq!(r.reviewer_activity.steps, 2);
        // Routed by file to worker-2.
        assert_eq!(r.findings[0].worker.as_deref(), Some("w2"));
        assert!(
            r.log
                .iter()
                .any(|l| l.who == "syna" && l.text.contains("APPROVE_WITH_COMMENTS"))
        );
        // Finishing archives the syna review.
        let fx = ev(&mut r, Event::Gate(GateAction::Discard));
        assert!(fx.contains(&Effect::SynaArchive {
            review_id: "r-1".into()
        }));
    }

    #[test]
    fn syna_rework_rounds_and_escalation() {
        let (mut r, _) = to_syna_review();
        submitted(&mut r, 1, 1);
        for round in 1..=3u8 {
            assert_eq!(r.review_round, round);
            let fx = ev(
                &mut r,
                Event::SynaDone {
                    round,
                    verdict: "REQUEST_CHANGES".into(),
                    findings: vec![syna_finding(
                        Severity::Blocking,
                        "src/limit.rs",
                        &format!("A1 bug {round}"),
                    )],
                },
            );
            if round < 3 {
                assert_eq!(r.stage, Stage::Build);
                let w1 = r.workers[0].pane_id.clone();
                assert_eq!(prompts_to(&fx, &w1).len(), 1);
                let fx = report(
                    &mut r,
                    &w1,
                    Report::Done {
                        summary: "fixed A1".into(),
                    },
                );
                assert_eq!(r.stage, Stage::Review);
                let sr = syna_reviews(&fx);
                assert_eq!(sr.len(), 1);
                assert_eq!(sr[0].0, round + 1);
                // A rereview: names the previous blocking finding, not the whole request.
                assert!(
                    sr[0].1.starts_with(&format!("Round {}.", round + 1)),
                    "{}",
                    sr[0].1
                );
                assert!(sr[0].1.contains("A1 bug"));
                assert!(sr[0].1.contains("worker-1: fixed A1"));
                assert_eq!(spawns(&fx, Role::Reviewer), 0);
                submitted(&mut r, round + 1, (round + 1) as u32);
            } else {
                // Budget reached: the gate, no syna round 4.
                assert_eq!(r.stage, Stage::Gate);
                assert_eq!(r.blocker, Some(Blocker::Gate));
                assert_eq!(r.review_halt, Some(ReviewHalt::BudgetReached));
                assert!(syna_reviews(&fx).is_empty());
                assert!(r.syna.error.is_none());
            }
        }
        // Retry only applies to a failed syna review.
        let fx = ev(&mut r, Event::Escalation(EscalationAction::RetryReview));
        assert!(fx.is_empty());
        assert_eq!(r.blocker, Some(Blocker::Gate));
        // A full review restarts the budget, on the unchanged diff too.
        let same = r.reviewed_diff.clone().unwrap();
        let mut fx = super::step(&mut r, Event::FullReview, &cfg(), T0 + 2);
        fx.extend(hashed(&mut r, &same, &cfg()));
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.shown_round(), 1);
        assert_eq!(syna_reviews(&fx)[0].0, 4);
    }

    /// Drives a syna run to its last allowed round with blocking findings in between.
    fn syna_to_last_round() -> Run {
        let (mut r, _) = to_syna_review();
        submitted(&mut r, 1, 1);
        for round in 1..3u8 {
            ev(
                &mut r,
                Event::SynaDone {
                    round,
                    verdict: "REQUEST_CHANGES".into(),
                    findings: vec![syna_finding(
                        Severity::Blocking,
                        "src/limit.rs",
                        &format!("A1 bug {round}"),
                    )],
                },
            );
            let w1 = r.workers[0].pane_id.clone();
            report(
                &mut r,
                &w1,
                Report::Done {
                    summary: "fixed".into(),
                },
            );
            submitted(&mut r, round + 1, (round + 1) as u32);
        }
        assert_eq!(r.review_round, 3);
        r
    }

    #[test]
    fn approved_syna_with_agreed_minor_enters_the_gate() {
        use crate::factory::syna::{SynaCounts, SynaFinding, SynaResult, to_report_findings};
        let mut r = syna_to_last_round();
        let res = SynaResult {
            verdict: "APPROVE_WITH_COMMENTS".into(),
            counts: SynaCounts { blocking: Some(0) },
            findings: vec![SynaFinding {
                id: "B1".into(),
                status: "agreed".into(),
                severity: "minor".into(),
                file: Some("src/limit.rs".into()),
                line: Some(3),
                title: "doc nit".into(),
                body: String::new(),
            }],
        };
        let fx = ev(
            &mut r,
            Event::SynaDone {
                round: 3,
                verdict: res.verdict.clone(),
                findings: to_report_findings(&res),
            },
        );
        assert_eq!(r.stage, Stage::Gate);
        assert!(r.reviewer_approved);
        assert_ne!(r.blocker, Some(Blocker::Escalation));
        let w1 = r.workers[0].pane_id.clone();
        let w2 = r.workers[1].pane_id.clone();
        assert!(prompts_to(&fx, &w1).is_empty() && prompts_to(&fx, &w2).is_empty());
    }

    #[test]
    fn extra_round_ignored_without_blocking_findings() {
        let mut r = syna_to_last_round();
        // An escalation during the last round, after a verdict without open findings.
        ev(
            &mut r,
            Event::Failed {
                error: "x".into(),
                fatal: false,
            },
        );
        r.findings.push(Finding {
            id: "fx".into(),
            severity: Severity::Blocking,
            worker: None,
            file: None,
            line: None,
            text: "x".into(),
            round: 3,
            overridden: false,
            sent: false,
            repeat_of: None,
            level: None,
            muted: false,
        });
        r.reviewer_activity.verdict = true;
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        assert!(r.offers_extra_round());
        for f in &mut r.findings {
            f.overridden = true;
        }
        assert!(!r.offers_extra_round());
        let fx = ev(&mut r, Event::Escalation(EscalationAction::ExtraRound));
        assert!(fx.is_empty());
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        assert_eq!(r.stage, Stage::Review);
        assert!(
            r.log
                .iter()
                .any(|l| l.text.contains("ignored an extra round"))
        );
    }

    #[test]
    fn syna_failure_retry_and_builtin_fallback() {
        let (mut r, _) = to_syna_review();
        submitted(&mut r, 1, 1);
        ev(
            &mut r,
            Event::SynaFailed {
                round: 1,
                error: "claude kept failing".into(),
            },
        );
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        assert_eq!(r.syna.error.as_deref(), Some("claude kept failing"));
        assert!(r.needs_you());
        // Retry: the same round again.
        let fx = ev(&mut r, Event::Escalation(EscalationAction::RetryReview));
        assert_eq!(r.blocker, None);
        assert!(r.syna.error.is_none());
        assert_eq!(r.review_round, 1);
        let sr = syna_reviews(&fx);
        assert_eq!(sr.len(), 1);
        assert_eq!(sr[0].0, 1);
        submitted(&mut r, 1, 2);
        ev(
            &mut r,
            Event::SynaFailed {
                round: 1,
                error: "syna unreachable".into(),
            },
        );
        // Fall back to the built-in reviewer for this round.
        let fx = ev(&mut r, Event::Escalation(EscalationAction::BuiltinReview));
        assert_eq!(spawns(&fx, Role::Reviewer), 1);
        assert!(syna_reviews(&fx).is_empty());
        assert_eq!(r.review_round, 1);
        assert!(r.syna.error.is_none());
        // A late syna result for this round no longer counts.
        ev(
            &mut r,
            Event::SynaDone {
                round: 1,
                verdict: "REQUEST_CHANGES".into(),
                findings: vec![syna_finding(Severity::Blocking, "src/limit.rs", "late")],
            },
        );
        assert!(r.findings.is_empty());
        assert_eq!(r.stage, Stage::Review);
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        assert!(r.reviewer_approved);
    }

    #[test]
    fn syna_stale_results_are_ignored() {
        let (mut r, _) = to_syna_review();
        submitted(&mut r, 1, 1);
        // A full review starts round 2 and cancels round 1.
        let fx = ev(&mut r, Event::FullReview);
        assert!(fx.contains(&Effect::SynaCancel {
            review_id: "r-1".into()
        }));
        let sr = syna_reviews(&fx);
        assert_eq!(sr[0].0, 2);
        assert!(sr[0].1.contains("Request:"));
        assert!(r.syna.full);
        for e in [
            Event::SynaDone {
                round: 1,
                verdict: "APPROVE".into(),
                findings: vec![],
            },
            Event::SynaFailed {
                round: 1,
                error: "cancelled".into(),
            },
        ] {
            ev(&mut r, e);
            assert_eq!(r.stage, Stage::Review);
            assert_eq!(r.blocker, None);
        }
        // A stale submit keeps the review id but not the iteration.
        ev(
            &mut r,
            Event::SynaSubmitted {
                round: 1,
                review_id: "r-1".into(),
                iteration: 1,
            },
        );
        assert_eq!(r.syna.iteration, None);
        // Results while building are ignored too.
        submitted(&mut r, 2, 2);
        let o = orch(&r);
        report(
            &mut r,
            &o,
            Report::Plan {
                tasks: vec![task("more", "src/more.rs", None)],
            },
        );
        let fx = ev(&mut r, Event::FollowUp { accept: true });
        assert!(fx.contains(&Effect::SynaCancel {
            review_id: "r-1".into()
        }));
        assert_eq!(r.stage, Stage::Build);
        ev(
            &mut r,
            Event::SynaDone {
                round: 2,
                verdict: "APPROVE".into(),
                findings: vec![],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        // The built-in reviewer's reports are not affected by syna events on a builtin run.
        let mut b = to_review();
        ev(
            &mut b,
            Event::SynaDone {
                round: 1,
                verdict: "APPROVE".into(),
                findings: vec![],
            },
        );
        assert_eq!(b.stage, Stage::Review);
    }

    #[test]
    fn syna_retry_keeps_a_full_review_full() {
        let (mut r, _) = to_syna_review();
        submitted(&mut r, 1, 1);
        ev(
            &mut r,
            Event::SynaDone {
                round: 1,
                verdict: "REQUEST_CHANGES".into(),
                findings: vec![syna_finding(Severity::Blocking, "src/limit.rs", "A1")],
            },
        );
        done_all(&mut r);
        submitted(&mut r, 2, 2);
        ev(&mut r, Event::FullReview);
        assert_eq!(r.review_round, 3);
        ev(
            &mut r,
            Event::SynaFailed {
                round: 3,
                error: "boom".into(),
            },
        );
        let fx = ev(&mut r, Event::Escalation(EscalationAction::RetryReview));
        let sr = syna_reviews(&fx);
        // Not "Round 3." with the previous findings: the whole intent again.
        assert!(sr[0].1.contains("Request:"), "{}", sr[0].1);
        ev(
            &mut r,
            Event::SynaFailed {
                round: 3,
                error: "boom".into(),
            },
        );
        let fx = ev(&mut r, Event::Escalation(EscalationAction::BuiltinReview));
        let prompt = fx
            .iter()
            .find_map(|e| match e {
                Effect::SpawnPane { prompt, .. } => Some(prompt.clone()),
                Effect::SendPrompt { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap();
        assert!(prompt.contains("Review the whole diff"), "{prompt}");
    }

    #[test]
    fn syna_pause_holds_review_and_abort_archives() {
        let (mut r, _) = started();
        r.reviewer = RunReviewer::Syna;
        plan(&mut r, vec![task("a", "a.rs", None)]);
        step(&mut r, Event::Pause, &cfg(), T0);
        let p = r.workers[0].pane_id.clone();
        let e = Event::Report {
            pane_id: p,
            report: Report::Done {
                summary: "done".into(),
            },
        };
        let fx = step(&mut r, e.clone(), &cfg(), T0);
        let (now, held) = split_paused(&r, &e, fx);
        assert!(syna_reviews(&now).is_empty());
        assert_eq!(syna_reviews(&held).len(), 1);
        submitted(&mut r, 1, 1);
        let fx = ev(&mut r, Event::Abort);
        assert!(fx.contains(&Effect::SynaArchive {
            review_id: "r-1".into()
        }));
        assert_eq!(r.stage, Stage::Failed);
    }

    #[test]
    fn syna_failure_override_does_not_skip_review() {
        let (mut r, _) = to_syna_review();
        submitted(&mut r, 1, 1);
        ev(
            &mut r,
            Event::SynaDone {
                round: 1,
                verdict: "REQUEST_CHANGES".into(),
                findings: vec![syna_finding(Severity::Blocking, "src/limit.rs", "A1")],
            },
        );
        done_all(&mut r);
        submitted(&mut r, 2, 2);
        ev(
            &mut r,
            Event::SynaFailed {
                round: 2,
                error: "boom".into(),
            },
        );
        ev(
            &mut r,
            Event::OverrideFinding {
                finding_id: "f1".into(),
            },
        );
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.blocker, Some(Blocker::Escalation));
        // ToGate still works after a failure and clears the error.
        ev(&mut r, Event::Escalation(EscalationAction::ToGate));
        assert_eq!(r.stage, Stage::Gate);
        assert!(r.syna.error.is_none());
    }

    /// A PR run landed: reviewer approved, PR created at `pr`.
    fn landed_pr(pr: &str) -> Run {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0 + 2,
        );
        step(
            &mut r,
            Event::PrCreated {
                url: Some(pr.into()),
            },
            &cfg(),
            T0 + 3,
        );
        assert_eq!(r.stage, Stage::Done);
        r
    }

    #[test]
    fn merged_run_keeps_its_orchestrator() {
        let mut r = local_merge_at_gate();
        let o = orch(&r);
        let rv = reviewer(&r);
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0 + 1,
        );
        send(&mut r, "ci", "later", true);
        let workers: Vec<Id> = r.workers.iter().map(|w| w.pane_id.clone()).collect();
        let fx = step(
            &mut r,
            Event::Merged {
                into: "main".into(),
                commit: Some("abc".into()),
            },
            &cfg(),
            T0 + 2,
        );
        assert_eq!(r.stage, Stage::Done);
        let k = kills(&fx);
        assert!(!k.contains(&o));
        assert!(k.contains(&rv));
        assert!(r.workers.iter().all(|w| w.status == WorkerStatus::Stopped));
        assert!(workers.iter().all(|w| prompts_to(&fx, w).is_empty()));
        let p = prompts_to(&fx, &o);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("merged into main") && p[0].contains("mimir report plan"));
        assert!(!fx.contains(&Effect::Archive));
        // The waiting message is kept for the orchestrator's next turn.
        assert_eq!(r.inbox.len(), 1);
        let fx = step(
            &mut r,
            Event::PaneIdle {
                pane_id: o.clone(),
                last_message: None,
            },
            &cfg(),
            T0 + 3,
        );
        assert!(prompts_to(&fx, &o)[0].contains("later"));
        assert!(r.inbox.is_empty());
        // Messages go straight to an idle orchestrator.
        let fx = send(&mut r, "ci", "now", false);
        assert_eq!(prompts_to(&fx, &o).len(), 1);
    }

    #[test]
    fn done_run_takes_a_follow_up() {
        let mut r = landed_pr("https://x/pr/1");
        let o = orch(&r);
        let w1 = r.workers[0].pane_id.clone();
        let rv = reviewer(&r);
        // Only the orchestrator's plan, pr-draft and log reports are accepted now.
        let err = check_report(&r, &o, &Report::Ask { questions: vec![] }).unwrap_err();
        assert!(
            err.contains("r-abcd is Done") && err.contains("follow-up plan"),
            "{err}"
        );
        let err = check_report(
            &r,
            &w1,
            &Report::Done {
                summary: "x".into(),
            },
        )
        .unwrap_err();
        assert!(err.contains("is Done"), "{err}");
        assert!(check_report(&r, &rv, &Report::Approve { note: None }).is_err());
        assert!(check_report(&r, &o, &Report::Plan { tasks: vec![] }).is_err());
        assert!(
            check_report(
                &r,
                &o,
                &Report::PrDraft {
                    title: "T".into(),
                    body: "B".into()
                }
            )
            .is_ok()
        );
        assert!(check_report(&r, &w1, &Report::Log { text: "x".into() }).is_ok());
        // Other events leave the run alone.
        assert!(step(&mut r, Event::FullReview, &cfg(), T0 + 4).is_empty());
        assert_eq!(r.stage, Stage::Done);

        let fx = plan(&mut r, follow_up_tasks());
        assert!(fx.is_empty());
        assert_eq!(r.pending_plan.as_ref().unwrap().tasks.len(), 3);
        assert!(r.needs_you());
        let fx = step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 5);
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.pr_url.as_deref(), Some("https://x/pr/1"));
        assert!(r.merged_into.is_none());
        assert_eq!(r.pr_draft, PrDraft::default());
        // The stopped workers are resumed with their new tasks (a prompt to a stopped pane
        // restarts it), not spawned afresh.
        assert_eq!(spawns(&fx, Role::Worker), 0);
        assert_eq!(prompts_to(&fx, &w1).len(), 1);
        assert!(r.workers.iter().all(|w| w.status == WorkerStatus::Starting));
        assert_eq!(prompts_to(&fx, &o).len(), 1);

        // Review, gate, and landing again updates the same PR.
        done_all(&mut r);
        assert_eq!(r.stage, Stage::Review);
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        assert_eq!(r.stage, Stage::Gate);
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0 + 6,
        );
        step(
            &mut r,
            Event::PrCreated {
                url: Some("https://x/pr/1".into()),
            },
            &cfg(),
            T0 + 7,
        );
        assert_eq!(r.stage, Stage::Done);
        assert_eq!(r.log.last().unwrap().text, "PR updated: https://x/pr/1");
    }

    #[test]
    fn follow_up_from_a_merged_run_clears_the_merge() {
        let mut r = local_merge_at_gate();
        step(
            &mut r,
            Event::Gate(GateAction::Approve {
                title: "T".into(),
                body: "B".into(),
            }),
            &cfg(),
            T0 + 1,
        );
        step(
            &mut r,
            Event::Merged {
                into: "main".into(),
                commit: None,
            },
            &cfg(),
            T0 + 2,
        );
        plan(&mut r, follow_up_tasks());
        step(&mut r, Event::FollowUp { accept: true }, &cfg(), T0 + 3);
        assert_eq!(r.stage, Stage::Build);
        assert!(r.merged_into.is_none());
    }

    #[test]
    fn archive_ends_a_done_run() {
        let mut r = landed_pr("https://x/pr/1");
        let o = orch(&r);
        send(&mut r, "ci", "queued", true);
        plan(&mut r, follow_up_tasks());
        let fx = step(&mut r, Event::Archive, &cfg(), T0 + 5);
        assert_eq!(kills(&fx), vec![o.clone()]);
        assert!(fx.contains(&Effect::Archive));
        assert!(r.archived && r.is_closed());
        assert_eq!(r.stage, Stage::Done);
        assert!(r.inbox.is_empty() && r.pending_plan.is_none());
        assert!(r.log.iter().any(|l| l.text == "archived the run"));
        // Archived: inert.
        assert!(check_send(&r).is_err());
        assert!(
            check_report(
                &r,
                &o,
                &Report::Plan {
                    tasks: follow_up_tasks()
                }
            )
            .is_err()
        );
        assert!(plan(&mut r, follow_up_tasks()).is_empty());
        assert!(r.pending_plan.is_none());
        assert!(step(&mut r, Event::Archive, &cfg(), T0 + 6).is_empty());
    }

    #[test]
    fn archive_is_a_no_op_on_an_active_run() {
        let mut r = to_review();
        let fx = step(&mut r, Event::Archive, &cfg(), T0 + 5);
        assert!(fx.is_empty());
        assert!(!r.archived);
        assert_eq!(r.stage, Stage::Review);
        assert!(r.log.last().unwrap().text.contains("only a finished run"));
    }

    #[test]
    fn archive_a_failed_run() {
        let (mut r, _) = started();
        step(&mut r, Event::Abort, &cfg(), T0 + 1);
        let fx = step(&mut r, Event::Archive, &cfg(), T0 + 2);
        // Its panes were stopped when it failed.
        assert_eq!(fx, vec![Effect::Archive]);
        assert!(r.archived);
    }

    #[test]
    fn discard_marks_the_run_archived() {
        let mut r = to_review();
        let rv = reviewer(&r);
        report(&mut r, &rv, Report::Approve { note: None });
        let fx = step(&mut r, Event::Gate(GateAction::Discard), &cfg(), T0 + 2);
        assert!(fx.contains(&Effect::Archive));
        assert!(r.archived && r.stage == Stage::Discarded);
    }

    /// A run in review with findings approval on: the reviewer reports two blocking
    /// findings (f1 for worker-1, f2 for worker-2) and a nit (f3).
    fn findings_waiting() -> (Run, Vec<Effect>) {
        let mut r = to_review();
        r.approve_findings = true;
        let rv = reviewer(&r);
        let fx = report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![
                    blocking("worker-1", "off by one"),
                    blocking("worker-2", "missing check"),
                    ReportFinding {
                        severity: Severity::Nit,
                        ..blocking("worker-1", "rename x")
                    },
                ],
            },
        );
        (r, fx)
    }

    fn approve(r: &mut Run, skip: &[&str]) -> Vec<Effect> {
        step(
            r,
            Event::ApproveFindings {
                skip: skip.iter().map(|s| s.to_string()).collect(),
            },
            &cfg(),
            T0 + 3,
        )
    }

    #[test]
    fn findings_go_straight_back_without_approval() {
        let mut r = to_review();
        assert!(!r.approve_findings);
        let rv = reviewer(&r);
        let fx = report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "off by one")],
            },
        );
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.blocker, None);
        assert!(r.findings[0].sent);
        assert_eq!(worker_prompts(&r, &fx).len(), 1);
    }

    #[test]
    fn findings_wait_for_approval() {
        let (r, fx) = findings_waiting();
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.blocker, Some(Blocker::Findings));
        assert!(!r.reviewer_approved);
        assert!(worker_prompts(&r, &fx).is_empty());
        assert!(r.findings.iter().all(|f| !f.sent));
        let ids: Vec<&str> = r
            .findings_to_approve()
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(ids, ["f1", "f2", "f3"]);
        assert!(r.needs_you() && !r.stuck());
        // The reviewer can't report the round again while it waits.
        let rv = reviewer(&r);
        let err = check_report(&r, &rv, &Report::Approve { note: None }).unwrap_err();
        assert!(err.contains("wait"), "{err}");
    }

    #[test]
    fn approval_sends_only_the_kept_findings() {
        let (mut r, _) = findings_waiting();
        let w1 = r.workers[0].pane_id.clone();
        let w2 = r.workers[1].pane_id.clone();
        let fx = approve(&mut r, &["f1"]);
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.blocker, None);
        let f = |id: &str| r.findings.iter().find(|f| f.id == id).unwrap();
        assert!(f("f1").overridden && !f("f1").sent);
        assert!(f("f2").sent && f("f3").sent);
        let to1 = prompts_to(&fx, &w1);
        let to2 = prompts_to(&fx, &w2);
        assert_eq!(to1.len(), 1);
        assert!(to1[0].contains("rename x") && !to1[0].contains("off by one"));
        assert!(to2[0].contains("missing check"));
        assert!(
            r.log
                .iter()
                .any(|l| l.text.starts_with("skipped finding f1"))
        );
        assert!(
            r.log
                .iter()
                .any(|l| l.text == "approved 2 finding(s) for rework, skipped 1")
        );
    }

    #[test]
    fn skipping_every_blocking_finding_goes_to_the_gate() {
        let (mut r, _) = findings_waiting();
        let fx = approve(&mut r, &["f1", "f2"]);
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.blocker, Some(Blocker::Gate));
        assert!(r.reviewer_approved);
        assert_eq!(r.review_halt, None);
        assert!(worker_prompts(&r, &fx).is_empty());
        assert!(r.findings.iter().all(|f| !f.sent));
    }

    #[test]
    fn skipped_finding_stays_skipped_when_raised_again() {
        let (mut r, _) = findings_waiting();
        approve(&mut r, &["f1"]);
        done_all(&mut r);
        assert_eq!(r.review_round, 2);
        let rv = reviewer(&r);
        // f1 was skipped (never sent), f2 was sent: both come back.
        let fx = report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![
                    blocking("worker-1", "off by one"),
                    blocking("worker-2", "missing check"),
                ],
            },
        );
        let (f4, f5) = (&r.findings[3], &r.findings[4]);
        assert_eq!(f4.repeat_of.as_deref(), Some("f1"));
        assert!(f4.overridden);
        assert_eq!(f5.repeat_of.as_deref(), Some("f2"));
        assert!(!f5.overridden);
        // Only an unresolved repeat blocks: nothing to approve, stalled at the gate.
        assert!(r.findings_to_approve().is_empty());
        assert!(worker_prompts(&r, &fx).is_empty());
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.review_halt, Some(ReviewHalt::Stalled));
    }

    #[test]
    fn turning_approval_off_sends_everything() {
        let (mut r, _) = findings_waiting();
        let fx = step(
            &mut r,
            Event::SetOptions {
                skip_review: None,
                approve_findings: Some(false),
                target: None,
            },
            &cfg(),
            T0 + 3,
        );
        assert!(!r.approve_findings);
        assert_eq!(r.stage, Stage::Build);
        assert_eq!(r.blocker, None);
        assert!(r.findings.iter().all(|f| f.sent && !f.overridden));
        assert_eq!(worker_prompts(&r, &fx).len(), 2);
        assert!(
            r.log
                .iter()
                .any(|l| l.text == "review follow-ups: automatic")
        );
    }

    #[test]
    fn turning_approval_on_mid_run_holds_the_next_round() {
        let mut r = to_review();
        step(
            &mut r,
            Event::SetOptions {
                skip_review: None,
                approve_findings: Some(true),
                target: None,
            },
            &cfg(),
            T0 + 1,
        );
        assert!(r.approve_findings);
        assert!(
            r.log
                .iter()
                .any(|l| l.text == "review follow-ups: approve each round")
        );
        let rv = reviewer(&r);
        report(
            &mut r,
            &rv,
            Report::Findings {
                items: vec![blocking("worker-1", "off by one")],
            },
        );
        assert_eq!(r.blocker, Some(Blocker::Findings));
    }

    #[test]
    fn approval_outside_the_wait_is_ignored() {
        let mut r = to_review();
        let before = r.clone();
        let fx = approve(&mut r, &["f1"]);
        assert!(fx.is_empty());
        assert_eq!(r.stage, before.stage);
        assert_eq!(r.blocker, before.blocker);
        assert!(
            r.log
                .last()
                .is_some_and(|l| l.text.contains("ignored a findings approval"))
        );
    }

    #[test]
    fn waiting_findings_move_on_with_full_review_or_abort() {
        let (mut r, _) = findings_waiting();
        step(&mut r, Event::FullReview, &cfg(), T0 + 3);
        assert_eq!(r.stage, Stage::Review);
        assert_eq!(r.blocker, None);
        assert_eq!(r.review_round, 2);
        let (mut r, _) = findings_waiting();
        step(&mut r, Event::Abort, &cfg(), T0 + 3);
        assert_eq!(r.stage, Stage::Failed);
        assert_eq!(r.blocker, None);
    }

    #[test]
    fn override_while_waiting_only_marks() {
        let (mut r, _) = findings_waiting();
        let fx = step(
            &mut r,
            Event::OverrideFinding {
                finding_id: "f1".into(),
            },
            &cfg(),
            T0 + 3,
        );
        assert!(fx.is_empty());
        assert_eq!(r.blocker, Some(Blocker::Findings));
        assert!(r.findings[0].overridden);
        let ids: Vec<&str> = r
            .findings_to_approve()
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(ids, ["f2", "f3"]);
    }

    #[test]
    fn run_saved_before_findings_approval_loads_off() {
        let r = to_review();
        let mut v = serde_json::to_value(&r).unwrap();
        v.as_object_mut().unwrap().remove("approve_findings");
        let back: Run = serde_json::from_value(v).unwrap();
        assert!(!back.approve_findings);
        let msg: crate::protocol::ClientMsg =
            serde_json::from_str(r#"{"SetRunOptions":{"run_id":"r","skip_review":true}}"#).unwrap();
        assert!(matches!(
            msg,
            crate::protocol::ClientMsg::SetRunOptions {
                approve_findings: None,
                ..
            }
        ));
        let msg: crate::protocol::ClientMsg =
            serde_json::from_str(r#"{"NewRun":{"project_id":"p","request":"x"}}"#).unwrap();
        assert!(matches!(
            msg,
            crate::protocol::ClientMsg::NewRun {
                approve_findings: false,
                ..
            }
        ));
    }

    // ---- act_on: muted findings ----

    fn lvl(sev: Severity, level: &str, worker: &str, text: &str) -> ReportFinding {
        ReportFinding {
            severity: sev,
            level: Some(level.into()),
            ..blocking(worker, text)
        }
    }

    fn report_with(r: &mut Run, cfg: &EngineCfg, items: Vec<ReportFinding>) -> Vec<Effect> {
        let rv = reviewer(r);
        step(
            r,
            Event::Report {
                pane_id: rv,
                report: Report::Findings { items },
            },
            cfg,
            T0 + 1,
        )
    }

    fn act_on(levels: &[&str]) -> EngineCfg {
        EngineCfg {
            act_on: levels.iter().map(|s| s.to_string()).collect(),
            ..cfg()
        }
    }

    #[test]
    fn muted_nits_are_recorded_but_not_sent_and_dont_hold_the_run() {
        let mut r = to_review();
        let c = act_on(&["critical", "major", "minor"]);
        let fx = report_with(
            &mut r,
            &c,
            vec![
                lvl(Severity::Nit, "nit", "worker-1", "rename x"),
                lvl(Severity::Nit, "nit", "worker-2", "tidy y"),
            ],
        );
        assert!(r.findings.iter().all(|f| f.muted && !f.sent));
        assert_eq!(r.findings[0].level.as_deref(), Some("nit"));
        assert!(worker_prompts(&r, &fx).is_empty());
        assert_eq!(r.stage, Stage::Gate);
        assert!(r.reviewer_approved);
        assert!(
            r.log
                .iter()
                .any(|l| l.text == "round 1: 0 blocking, 0 nit(s), 2 muted")
        );
    }

    #[test]
    fn muted_findings_are_not_sent_with_the_acted_on_ones() {
        let mut r = to_review();
        let c = act_on(&["critical", "major", "minor"]);
        let fx = report_with(
            &mut r,
            &c,
            vec![
                lvl(Severity::Blocking, "major", "worker-1", "off by one"),
                lvl(Severity::Nit, "nit", "worker-1", "rename x"),
            ],
        );
        assert_eq!(r.stage, Stage::Build);
        assert!(r.findings[0].sent && !r.findings[0].muted);
        assert!(r.findings[1].muted && !r.findings[1].sent);
        let p = worker_prompts(&r, &fx);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("off by one") && !p[0].contains("rename x"));
    }

    #[test]
    fn muted_blocking_finding_does_not_block() {
        let mut r = to_review();
        let c = act_on(&["critical", "minor", "nit"]);
        let fx = report_with(
            &mut r,
            &c,
            vec![lvl(Severity::Blocking, "major", "worker-1", "off by one")],
        );
        assert!(r.findings[0].muted && !r.findings[0].blocks());
        assert!(worker_prompts(&r, &fx).is_empty());
        assert_eq!(r.stage, Stage::Gate);
        assert_eq!(r.blocker, Some(Blocker::Gate));
    }

    #[test]
    fn muted_findings_are_not_offered_for_approval() {
        let mut r = to_review();
        r.approve_findings = true;
        let c = act_on(&["critical", "major", "minor"]);
        report_with(
            &mut r,
            &c,
            vec![
                lvl(Severity::Blocking, "major", "worker-1", "off by one"),
                lvl(Severity::Nit, "nit", "worker-1", "rename x"),
            ],
        );
        assert_eq!(r.blocker, Some(Blocker::Findings));
        let ids: Vec<&str> = r
            .findings_to_approve()
            .iter()
            .map(|f| f.id.as_str())
            .collect();
        assert_eq!(ids, ["f1"]);
    }

    #[test]
    fn default_act_on_mutes_nothing() {
        let mut r = to_review();
        report_with(
            &mut r,
            &cfg(),
            vec![
                lvl(Severity::Nit, "nit", "worker-1", "rename x"),
                // Unknown label: derived from the severity.
                lvl(Severity::Blocking, "bogus", "worker-1", "off by one"),
                blocking("worker-2", "missing check"),
            ],
        );
        assert!(r.findings.iter().all(|f| !f.muted));
        assert_eq!(r.stage, Stage::Build);
        assert!(r.findings.iter().all(|f| f.sent));
    }
}
