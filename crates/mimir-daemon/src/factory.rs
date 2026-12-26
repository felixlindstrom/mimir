//! Build factory: runs the pure engine (`mimir_core::factory::engine`) against the shared
//! state and executes its effects (sessions, agent panes, prompts, checks, the PR).
//!
//! - `dispatch*` applies one event to a run under the lock and queues the resulting
//!   effects. Effects run in order on a single executor task; slow ones (checks, diff
//!   stats, the PR) are spawned and report back with events.
//! - While a run is paused, effects that drive agents are held and flushed on resume.
//! - `schedule` (on the 500ms ticker) starts queued runs when a worker slot is free.

use super::pty;
use super::server::{self, Inner, Shared, lock};
use super::syna::{self, RoundEvent, RoundReq, SynaCfg};
use super::{dlog, naming, notify};
use crate::config::Config;
use crate::model::{
    AppState, Id, Pane, PaneKind, Project, Session, Status, Worktree, new_id, now_secs,
};
pub use mimir_core::factory::engine::Event;
use mimir_core::factory::engine::{self, Effect, EngineCfg};
use mimir_core::factory::{
    AgentQuestion, AskKind, Blocker, Check, CheckKind, CheckState, Role, Run, RunReviewer, Stage,
    Target, WorkerStatus, prompts,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Env var: when set (and not "0"), CreatePr and MergeLocal log the git/gh commands
/// instead of running them (no commit, push, PR or merge happens).
pub const DRY_RUN_ENV: &str = "MIMIR_FACTORY_DRY_RUN";
/// Delay between typing a prompt and pressing Enter.
const SUBMIT_DELAY: Duration = Duration::from_millis(300);
/// Wait after Esc dismissed a question dialog before typing the answer.
const DIALOG_DISMISS_DELAY: Duration = Duration::from_millis(400);
/// How often the ticker refreshes the diff stats of a building/reviewing run.
const LIVE_DIFF_EVERY: Duration = Duration::from_secs(3);
/// Upper bound for a gate check command.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// A hooked orchestrator marked Working that has printed nothing for this long is taken to
/// have been interrupted (its spinner would keep printing otherwise).
const STALL_AFTER: Duration = Duration::from_secs(15);

type Batch = (Id, Vec<Effect>);

/// Factory runtime state kept in the daemon (not persisted).
pub struct FactoryRt {
    tx: UnboundedSender<Batch>,
    /// Effects held while a run is paused.
    held: HashMap<Id, Vec<Effect>>,
    /// Initial prompt for the next (re)start of a pane, consumed by `pty::spawn`.
    pub pending_prompts: HashMap<Id, String>,
    /// Prompts per pane that were dispatched (queued for the executor) but not yet typed or
    /// handed to a (re)start. A pane with one counts as busy for `mimir send`, so a second
    /// message can't be typed into an agent that is still booting for the first.
    prompts_inflight: HashMap<Id, usize>,
    /// Base branch per project id.
    bases: HashMap<Id, String>,
    /// Runs with a diff refresh in flight; `true` asks for one more pass when it ends.
    diff_inflight: HashMap<Id, bool>,
    /// When each run's diff was last refreshed by the live ticker.
    diff_last: HashMap<Id, Instant>,
    /// The syna watcher of each run reviewed by syna: (generation, task).
    syna_watchers: HashMap<Id, (u64, tokio::task::AbortHandle)>,
    /// Serializes a run's syna requests that change its review (submit/rereview, cancel,
    /// archive), so a late cancel never hits the next round's iteration.
    syna_locks: HashMap<Id, Arc<tokio::sync::Mutex<()>>>,
    syna_gen: u64,
}

impl FactoryRt {
    pub fn new() -> (FactoryRt, UnboundedReceiver<Batch>) {
        let (tx, rx) = unbounded_channel();
        (
            FactoryRt {
                tx,
                held: HashMap::new(),
                pending_prompts: HashMap::new(),
                prompts_inflight: HashMap::new(),
                bases: HashMap::new(),
                diff_inflight: HashMap::new(),
                diff_last: HashMap::new(),
                syna_watchers: HashMap::new(),
                syna_locks: HashMap::new(),
                syna_gen: 0,
            },
            rx,
        )
    }
}

/// Worker slots in effect (runtime value, else the config default; at least 1).
pub fn effective_slots(state: &AppState, cfg: &Config) -> usize {
    let n = if state.worker_slots > 0 {
        state.worker_slots
    } else {
        cfg.factory.worker_slots
    };
    usize::from(n.max(1))
}

fn dry_run() -> bool {
    std::env::var(DRY_RUN_ENV).is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Base branch for a project: `[factory] pr_base` (per project, then global), else the
/// remote's default branch (origin/HEAD), else `main` or `master` if present, else "main".
pub fn compute_base(cfg: &Config, project: &Project) -> String {
    if let Some(b) = cfg
        .factory
        .pr_base(&project.name)
        .filter(|b| !b.trim().is_empty())
    {
        return b.trim().to_string();
    }
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&project.path)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    if let Some(r) = git(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]) {
        let b = r.strip_prefix("origin/").unwrap_or(&r).to_string();
        if !b.is_empty() {
            return b;
        }
    }
    for b in ["main", "master"] {
        if git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{b}"),
        ])
        .is_some()
        {
            return b.to_string();
        }
    }
    "main".into()
}

pub(crate) fn base_for_project(g: &mut Inner, project_id: &str) -> String {
    if let Some(b) = g.factory.bases.get(project_id) {
        return b.clone();
    }
    let Some(p) = g.state.project(project_id).cloned() else {
        return "main".into();
    };
    let b = compute_base(&g.config, &p);
    g.factory.bases.insert(project_id.to_string(), b.clone());
    b
}

/// Latest context size of each pane in a run's session.
fn pane_context(state: &AppState, run_id: &str) -> std::collections::HashMap<Id, u64> {
    let Some(sid) = state.run(run_id).and_then(|r| r.session_id.as_deref()) else {
        return Default::default();
    };
    state
        .sessions
        .iter()
        .filter(|s| s.id == sid)
        .flat_map(|s| &s.panes)
        .filter_map(|p| Some((p.id.clone(), p.context_tokens?)))
        .collect()
}

/// Apply an event to a run (takes the lock). Returns false if there is no such run.
pub fn dispatch(shared: &Shared, run_id: &str, ev: Event) -> bool {
    let mut g = lock(shared);
    dispatch_locked(&mut g, run_id, ev)
}

/// Apply an event to a run with the lock held: step the engine, queue its effects,
/// broadcast the state and notify if the run now needs the user.
pub fn dispatch_locked(g: &mut Inner, run_id: &str, ev: Event) -> bool {
    let Some(project_id) = g.state.run(run_id).map(|r| r.project_id.clone()) else {
        return false;
    };
    let slots = effective_slots(&g.state, &g.config);
    let cfg = EngineCfg {
        max_review_rounds: g.config.factory.max_review_rounds.max(1),
        free_slots: slots.saturating_sub(g.state.busy_slots()),
        base: base_for_project(g, &project_id),
        fresh_worker_after: g.config.factory.fresh_worker_after,
        pane_context: pane_context(&g.state, run_id),
        act_on: g.config.factory.act_on.clone(),
    };
    let resume = matches!(ev, Event::Resume);
    let run = g.state.run_mut(run_id).expect("checked above");
    let before = run.needs_you();
    let questions_before = run.agent_questions.clone();
    let fx = engine::step(run, ev.clone(), &cfg, now_secs());
    let (now, held) = engine::split_paused(run, &ev, fx);
    let after = run.needs_you();
    let asked: Vec<AgentQuestion> = run
        .agent_questions
        .iter()
        .filter(|q| !questions_before.contains(q))
        .cloned()
        .collect();
    let paused = run.paused;

    let mut batch = vec![];
    if resume && !paused {
        batch.extend(g.factory.held.remove(run_id).unwrap_or_default());
        // A syna round whose held submit was lost (held effects live only in memory, so a
        // daemon restart drops them) would wait forever: submit it now.
        if !batch.iter().any(|e| matches!(e, Effect::SynaReview { .. }))
            && !g.factory.syna_watchers.contains_key(run_id)
            && let Some(r) = g.state.run(run_id).filter(|r| syna_stranded(r))
        {
            dlog!("run {run_id}: resubmitting its syna round on resume");
            batch.push(Effect::SynaReview {
                round: r.review_round,
                instructions: prompts::syna_instructions(r, r.syna.full),
            });
        }
    }
    batch.extend(now);
    for e in &batch {
        if let Effect::SendPrompt { pane_id, .. } = e {
            *g.factory
                .prompts_inflight
                .entry(pane_id.clone())
                .or_default() += 1;
        }
    }
    if !held.is_empty() {
        g.factory
            .held
            .entry(run_id.to_string())
            .or_default()
            .extend(held);
    }
    if !batch.is_empty() {
        let _ = g.factory.tx.send((run_id.to_string(), batch));
    }
    g.changed();
    let mut notified = false;
    for q in &asked {
        notified |= notify_question(g, run_id, q);
    }
    if !before && after && !notified {
        notify_needs_you(g, run_id);
    }
    true
}

/// The agent in this pane can't take a typed prompt right now: it is Working or at a
/// dialog (Waiting), its pane isn't created yet, or it was just (re)started or prompted and
/// hasn't reported since (its status says Idle then, but its input box may not be there
/// yet, or may be a trust screen), or a prompt for it is already on its way (dispatched, not
/// yet typed). A pane that is down and has no prompt on its way counts as free: a prompt
/// resumes it. A hooked agent marked Working that has printed nothing for `STALL_AFTER`
/// counts as free too: Claude sends no Stop hook when the user interrupts a turn with Esc.
pub(crate) fn pane_busy(g: &Inner, pane_id: &str) -> bool {
    let Some(pane) = g.state.find_pane(pane_id) else {
        return true;
    };
    if g.factory.pending_prompts.contains_key(pane_id)
        || g.factory
            .prompts_inflight
            .get(pane_id)
            .is_some_and(|n| *n > 0)
    {
        return true;
    }
    let rt = g.panes.get(pane_id);
    match pane.status {
        Status::Waiting => return true,
        Status::Working => {
            let stalled = rt
                .is_some_and(|rt| rt.alive && rt.hooked && rt.last_output.elapsed() >= STALL_AFTER);
            if !stalled {
                return true;
            }
        }
        _ => {}
    }
    rt.is_some_and(|rt| rt.alive && !rt.ready)
}

/// `pane_busy` for the run's orchestrator (free when it has none yet).
pub(crate) fn orchestrator_busy(g: &Inner, run: &Run) -> bool {
    run.orchestrator_pane
        .as_deref()
        .is_some_and(|p| pane_busy(g, p))
}

/// Deliver the waiting messages of runs whose orchestrator was interrupted (it is marked
/// Working but has been silent for `STALL_AFTER`): no hook says so, so nothing else would.
pub(crate) fn flush_stalled_inboxes(g: &mut Inner) {
    let runs: Vec<Id> = g
        .state
        .runs
        .iter()
        .filter(|r| !r.inbox.is_empty() && !r.paused && !r.is_closed())
        .filter(|r| {
            r.orchestrator_pane.as_deref().is_some_and(|p| {
                g.state
                    .find_pane(p)
                    .is_some_and(|pane| pane.status == Status::Working)
                    && g.panes.get(p).is_some_and(|rt| {
                        rt.alive && rt.hooked && rt.last_output.elapsed() >= STALL_AFTER
                    })
            })
        })
        .map(|r| r.id.clone())
        .collect();
    for id in runs {
        flush_inbox(g, &id);
    }
}

/// `mimir send`: hand a message to the run's orchestrator, or queue it in the run's inbox.
/// Returns the text for the sender, or why the message was refused (nothing is logged then).
pub(crate) fn send_to_run(
    g: &mut Inner,
    run_ref: &str,
    from: &str,
    text: &str,
) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty message".into());
    }
    let run = g.state.find_run(run_ref)?;
    engine::check_send(run)?;
    let (id, short) = (run.id.clone(), run.short_id());
    let busy = orchestrator_busy(g, run);
    let ev = Event::SendToOrchestrator {
        from: from.to_string(),
        text: text.to_string(),
        orchestrator_busy: busy,
    };
    if !dispatch_locked(g, &id, ev) {
        return Err(format!("no run {run_ref} (see `mimir runs`)"));
    }
    let waiting = g.state.run(&id).map_or(0, |r| r.inbox.len());
    if waiting > 0 {
        return Ok(format!(
            "queued for {short}: the orchestrator gets it on its next turn ({waiting} waiting)"
        ));
    }
    Ok(format!("delivered to the orchestrator of {short}"))
}

/// Deliver the run's waiting `mimir send` messages if its orchestrator can take them now.
pub(crate) fn flush_inbox(g: &mut Inner, run_id: &str) {
    let Some(run) = g.state.run(run_id).filter(|r| !r.inbox.is_empty()) else {
        return;
    };
    let busy = orchestrator_busy(g, run);
    dispatch_locked(
        g,
        run_id,
        Event::FlushInbox {
            orchestrator_busy: busy,
        },
    );
}

/// Whether some client is attached to (looking at) this pane right now.
pub(crate) fn watching_pane(g: &Inner, pane_id: &str) -> bool {
    g.clients
        .values()
        .any(|c| c.attached.as_deref() == Some(pane_id))
}

/// Desktop notification for a question an agent just raised, unless the user is attached
/// to that agent's pane (being in another pane of the run doesn't count). Returns whether
/// a notification was sent.
fn notify_question(g: &Inner, run_id: &str, q: &AgentQuestion) -> bool {
    if !g.config.notifications || watching_pane(g, &q.pane_id) {
        return false;
    }
    let Some(run) = g.state.run(run_id) else {
        return false;
    };
    let text: String = q.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = if text.chars().count() > 200 {
        format!("{}…", text.chars().take(200).collect::<String>())
    } else {
        text
    };
    let who = run.agent_name(&q.pane_id);
    let body = match q.kind {
        AskKind::Permission => format!("{} {who} is waiting at a prompt: {text}", run.short_id()),
        AskKind::Dialog | AskKind::Stopped => format!("{} {who} asks: {text}", run.short_id()),
    };
    notify::desktop(format!("mimir: {}", run.title), body);
    true
}

fn notify_needs_you(g: &Inner, run_id: &str) {
    if !g.config.notifications {
        return;
    }
    let Some(run) = g.state.run(run_id) else {
        return;
    };
    // Skip if the user is already looking at the cause: for run-level decisions (intake
    // questions, escalation, gate, a follow-up plan) any pane of the run's session counts;
    // for an agent that is stuck (stalled, at a prompt, asking) only that agent's pane does,
    // so a worker's question isn't swallowed while the user sits in the orchestrator.
    let watched = if run.blocker.is_some() || run.pending_plan.is_some() {
        let session = run.session_id.as_deref().and_then(|s| g.state.session(s));
        g.clients.values().any(|c| {
            c.attached
                .as_ref()
                .is_some_and(|a| session.is_some_and(|s| s.panes.iter().any(|p| &p.id == a)))
        })
    } else {
        run.workers
            .iter()
            .filter(|w| w.status == WorkerStatus::Stalled)
            .map(|w| &w.pane_id)
            .chain(run.waiting_panes.iter())
            .chain(run.agent_questions.iter().map(|q| &q.pane_id))
            .any(|p| watching_pane(g, p))
    };
    if watched {
        return;
    }
    let body = match (run.blocker, run.target) {
        _ if run.pending_plan.is_some() => "has a follow-up plan to confirm".to_string(),
        (Some(Blocker::Questions), _) => "has questions for you".to_string(),
        (Some(Blocker::Escalation), _) => "needs a decision".to_string(),
        (Some(Blocker::Findings), _) => "has review findings to approve".to_string(),
        (Some(Blocker::Gate), Target::Pr) => "is ready to create the PR".to_string(),
        (Some(Blocker::Gate), Target::LocalMerge) if run.in_place && !run.base.is_empty() => {
            format!("is ready to commit on {}", run.base)
        }
        (Some(Blocker::Gate), Target::LocalMerge) if !run.base.is_empty() => {
            format!("is ready to merge into {}", run.base)
        }
        (Some(Blocker::Gate), Target::LocalMerge) => "is ready to merge".to_string(),
        (None, _) if !run.agent_questions.is_empty() => "has an agent waiting on you".to_string(),
        (None, _) => "has a stalled worker".to_string(),
    };
    notify::desktop(
        format!("mimir: {}", run.title),
        format!("{} {body}", run.short_id()),
    );
}

/// Start queued runs while slots are free. Runs in intake/plan count as one slot each
/// (their orchestrator) so a burst of requests doesn't start all at once.
pub fn schedule(g: &mut Inner) {
    let slots = effective_slots(&g.state, &g.config);
    let busy = g.state.busy_slots();
    let planning = g
        .state
        .runs
        .iter()
        .filter(|r| matches!(r.stage, Stage::Intake | Stage::Plan))
        .count();
    let free = slots.saturating_sub(busy + planning);
    let mut queued: Vec<(u64, Id)> = g
        .state
        .runs
        .iter()
        .filter(|r| r.stage == Stage::Queued && !r.paused)
        .map(|r| (r.created_at, r.id.clone()))
        .collect();
    queued.sort();
    for (_, id) in queued.into_iter().take(free) {
        dispatch_locked(g, &id, Event::Start);
    }
}

/// Whether a run pane should stay down when the daemon (re)starts (stopped workers, the
/// reviewer at the gate or of a landed run, panes of archived, failed or discarded runs).
/// A landed (Done) run's orchestrator stays up for follow-ups.
pub fn pane_dormant(state: &AppState, pane_id: &str) -> bool {
    let Some((run, role)) = state.run_for_pane(pane_id) else {
        return false;
    };
    if run.is_closed() {
        return true;
    }
    match role {
        Role::Orchestrator => false,
        Role::Reviewer => matches!(run.stage, Stage::Gate | Stage::Done),
        Role::Worker => run
            .workers
            .iter()
            .any(|w| w.pane_id == pane_id && w.status == WorkerStatus::Stopped),
    }
}

/// Remove stale worker panes no role owns any more (agent panes titled after one of the
/// run's workers, left behind when a worker moved to a fresh pane). Returns their ids.
/// Shell panes, panes with other titles and archived sessions are left alone.
pub fn prune_retired_panes(state: &mut AppState) -> Vec<Id> {
    let mut removed = Vec::new();
    let AppState { sessions, runs, .. } = state;
    for s in sessions.iter_mut().filter(|s| !s.archived) {
        let Some(run) = s
            .run_id
            .as_ref()
            .and_then(|rid| runs.iter().find(|r| &r.id == rid))
        else {
            continue;
        };
        s.panes.retain(|p| {
            let stale = matches!(p.kind, PaneKind::Agent { .. })
                && run.role_of(&p.id).is_none()
                && run.workers.iter().any(|w| w.name == p.title);
            if stale {
                removed.push(p.id.clone());
            }
            !stale
        });
    }
    removed
}

/// Run agent panes that were mid-turn (saved as Working or Waiting) when the daemon
/// stopped, in runs that carry on. `claude --resume` brings the conversation back but
/// leaves it idle at the prompt, so these get a nudge to continue. Panes without an agent
/// session id start fresh, not resumed, so there is nothing to continue.
pub fn interrupted_panes(state: &AppState) -> Vec<Id> {
    state
        .sessions
        .iter()
        .filter(|s| !s.archived)
        .flat_map(|s| &s.panes)
        .filter(|p| matches!(p.status, Status::Working | Status::Waiting))
        .filter(|p| {
            matches!(&p.kind, PaneKind::Agent { agent_session_id: Some(id), .. } if !id.is_empty())
        })
        .filter(|p| {
            state
                .run_for_pane(&p.id)
                .is_some_and(|(r, _)| !r.paused && !r.is_closed())
        })
        .filter(|p| !pane_dormant(state, &p.id))
        .map(|p| p.id.clone())
        .collect()
}

/// Permission mode for a role.
pub fn permission_mode(cfg: &Config, role: Role) -> String {
    match role {
        Role::Worker => cfg.factory.worker_permission_mode.clone(),
        Role::Orchestrator | Role::Reviewer => cfg.factory.planner_permission_mode.clone(),
    }
}

/// Model for a run pane: the orchestrator's pick for a worker, else the role's configured
/// model, else None (the agent's default).
pub fn model(cfg: &Config, run: &Run, pane_id: &str) -> Option<String> {
    let f = &cfg.factory;
    let m = match run.role_of(pane_id)? {
        (Role::Orchestrator, _) => f.orchestrator_model.clone(),
        (Role::Reviewer, _) => f.reviewer_model.clone(),
        (Role::Worker, w) => w
            .and_then(|w| w.model.clone())
            .or_else(|| f.worker_model.clone()),
    };
    m.filter(|m| !m.trim().is_empty())
}

/// Effort for a run pane: the orchestrator's pick for a worker, else the role's configured
/// effort, else None (the agent's default). Unknown levels count as unset.
pub fn effort(cfg: &Config, run: &Run, pane_id: &str) -> Option<String> {
    let f = &cfg.factory;
    let e = match run.role_of(pane_id)? {
        (Role::Orchestrator, _) => f.orchestrator_effort.clone(),
        (Role::Reviewer, _) => f.reviewer_effort.clone(),
        (Role::Worker, w) => w
            .and_then(|w| w.effort.clone())
            .or_else(|| f.worker_effort.clone()),
    };
    e.and_then(|e| mimir_core::factory::effort_alias(&e).map(str::to_string))
}

/// Tools a role may use without a permission prompt.
pub fn allowed_tools(role: Role) -> &'static [&'static str] {
    match role {
        Role::Worker => &["Bash(mimir report:*)"],
        // The orchestrator also merges a moved base branch in for a local merge.
        Role::Orchestrator => &[
            "Bash(mimir report:*)",
            "Bash(git diff:*)",
            "Bash(git status:*)",
            "Bash(git log:*)",
            "Bash(git merge-base:*)",
            "Bash(git show:*)",
            "Bash(git merge:*)",
            "Bash(git add:*)",
            "Bash(git commit:*)",
        ],
        Role::Reviewer => &[
            "Bash(mimir report:*)",
            "Bash(git diff:*)",
            "Bash(git status:*)",
            "Bash(git log:*)",
            "Bash(git merge-base:*)",
            "Bash(git show:*)",
        ],
    }
}

/// Whether a pane's screen shows Claude Code's folder-trust question.
pub fn is_trust_prompt(screen: &str) -> bool {
    // vt100 `contents()` drops cursor moves, so words may run together: compare without spaces.
    let flat: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
    flat.contains("Yes,Itrustthisfolder") || flat.contains("Doyoutrustthefilesinthisfolder")
}

/// Keep each unfinished run's `waiting_panes` in line with its session's pane statuses,
/// logging when an agent starts waiting at a prompt. Called before every state broadcast.
pub fn sync_waiting(state: &mut AppState, now: u64) {
    let waiting: Vec<(usize, Vec<Id>)> = state
        .runs
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.is_closed())
        .map(|(i, r)| {
            let panes = r
                .session_id
                .as_deref()
                .and_then(|sid| state.session(sid))
                .map(|s| {
                    s.panes
                        .iter()
                        .filter(|p| p.status == Status::Waiting && r.role_of(&p.id).is_some())
                        .map(|p| p.id.clone())
                        .collect()
                })
                .unwrap_or_default();
            (i, panes)
        })
        .collect();
    for (i, panes) in waiting {
        let run = &mut state.runs[i];
        if run.waiting_panes == panes {
            continue;
        }
        let new: Vec<Id> = panes
            .iter()
            .filter(|p| !run.waiting_panes.contains(p))
            // Agents with a question on the run were already logged by the engine.
            .filter(|p| run.agent_question(p).is_none())
            .cloned()
            .collect();
        for p in &new {
            let who = run.agent_name(p);
            run.log(
                "mimir",
                format!("{who} is waiting at a prompt in its pane (permission or trust): attach to answer"),
                now,
            );
        }
        run.waiting_panes = panes;
    }
}

/// Record a file edited by a run worker (from a tool hook), worktree-relative, and make it
/// the worker's `last_file`. Returns true if the worker changed.
pub fn record_edit(state: &mut AppState, pane_id: &str, cwd: &Path, file: &str) -> bool {
    let Some(rel) = worktree_rel(cwd, file).filter(|r| !r.is_empty()) else {
        return false; // outside the worktree
    };
    let Some(w) = worker_by_pane(state, pane_id) else {
        return false;
    };
    let mut changed = false;
    if w.last_file != rel {
        w.last_file = rel.clone();
        changed = true;
    }
    if !w.files_touched.contains(&rel) {
        w.files_touched.push(rel);
        changed = true;
    }
    changed
}

fn worker_by_pane<'a>(
    state: &'a mut AppState,
    pane_id: &str,
) -> Option<&'a mut mimir_core::factory::Worker> {
    state
        .runs
        .iter_mut()
        .find_map(|run| run.workers.iter_mut().find(|w| w.pane_id == pane_id))
}

/// `file` relative to `cwd` (None if it is outside). Relative paths are kept as they are.
fn worktree_rel(cwd: &Path, file: &str) -> Option<String> {
    let p = Path::new(file);
    let rel = if p.is_absolute() {
        // Agents report resolved paths, while the pane cwd may go through a symlink
        // (or the other way round): also compare canonical forms.
        let canon = |x: &Path| std::fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
        p.strip_prefix(cwd)
            .map(Path::to_path_buf)
            .or_else(|_| canon(p).strip_prefix(canon(cwd)).map(Path::to_path_buf))
            .ok()?
    } else {
        p.to_path_buf()
    };
    Some(rel.to_string_lossy().trim_start_matches("./").to_string())
}

/// The reviewer pane started a turn: from now on its tool calls count for the current
/// review round (earlier ones belong to a turn left over from the previous round).
pub fn arm_reviewer(state: &mut AppState, pane_id: &str) -> bool {
    state
        .runs
        .iter_mut()
        .find(|r| {
            r.stage == Stage::Review
                && r.builtin_review_round()
                && r.reviewer_pane.as_deref() == Some(pane_id)
        })
        .is_some_and(|r| {
            let a = &mut r.reviewer_activity;
            let changed = a.round != 0 && a.finished_at.is_none() && !a.armed;
            a.armed |= changed;
            changed
        })
}

/// Set a worker's live "doing now" line (from a tool hook), or record a step of the
/// built-in reviewer in its run's `reviewer_activity` while that run is in review.
/// Returns true if anything changed.
pub fn set_doing(state: &mut AppState, pane_id: &str, doing: String, now: u64) -> bool {
    let Some(w) = worker_by_pane(state, pane_id) else {
        return state
            .runs
            .iter_mut()
            .find(|r| {
                r.stage == Stage::Review
                    && r.builtin_review_round()
                    && r.reviewer_pane.as_deref() == Some(pane_id)
            })
            .is_some_and(|r| r.reviewer_activity.armed && r.reviewer_activity.record(doing, now));
    };
    if w.doing == doing && w.doing_at == now {
        return false;
    }
    w.doing = doing;
    w.doing_at = now;
    true
}

/// Most characters of a "doing now" line.
const DOING_MAX: usize = 120;

/// Short description of the tool call in a hook payload, for a worker's "doing now" line:
/// `$ pnpm test`, `✎ src/a.rs`, `reading src/a.rs`, `searching 'foo'`, `subagent: …`,
/// `web: …`, else the tool name. Claude (`tool_name`/`tool_input`) and agy
/// (`toolCall.name`/`toolCall.args`) payloads. None for no tool and for `mimir report` and
/// `mimir hub` commands, so reports don't take over the line.
pub fn describe_tool(payload: &serde_json::Value, cwd: &Path) -> Option<String> {
    let tool = payload
        .get("tool_name")
        .or_else(|| payload.pointer("/toolCall/name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    let null = serde_json::Value::Null;
    let input = payload
        .get("tool_input")
        .or_else(|| payload.pointer("/toolCall/args"))
        .unwrap_or(&null);
    let field = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let path = |keys: &[&str]| {
        field(keys).map(|f| worktree_rel(cwd, &f).filter(|r| !r.is_empty()).unwrap_or(f))
    };
    let lower = tool.to_ascii_lowercase();
    let text = if matches!(
        lower.as_str(),
        "bash" | "run_command" | "shell" | "exec_command"
    ) {
        let cmd = field(&["command", "CommandLine", "cmd"])?;
        let line = shell_summary(&cmd);
        if line.contains("mimir report") || line.contains("mimir hub") {
            return None;
        }
        format!("$ {line}")
    } else if crate::agents::is_edit_tool(tool) {
        match edited_file(payload) {
            Some(f) => format!("✎ {}", worktree_rel(cwd, &f).unwrap_or(f)),
            None => format!("✎ {tool}"),
        }
    } else if matches!(
        lower.as_str(),
        "read" | "view_file" | "read_file" | "view_code_item"
    ) {
        format!(
            "reading {}",
            path(&["file_path", "AbsolutePath", "path", "File"]).unwrap_or_default()
        )
    } else if matches!(
        lower.as_str(),
        "grep" | "glob" | "grep_search" | "find_by_name" | "codebase_search" | "list_dir"
    ) {
        match field(&["pattern", "Query", "Pattern", "query", "SearchPattern"]) {
            Some(q) => format!("searching '{q}'"),
            None => match path(&["path", "DirectoryPath", "SearchDirectory"]) {
                Some(d) => format!("searching {d}"),
                None => "searching".to_string(),
            },
        }
    } else if matches!(lower.as_str(), "agent" | "task") {
        match field(&["description", "prompt"]) {
            Some(d) => format!("subagent: {d}"),
            None => "subagent".to_string(),
        }
    } else if lower.starts_with("web") || lower.contains("url") || lower == "search_web" {
        match field(&["query", "url", "Url", "Query"]) {
            Some(q) => format!("web: {q}"),
            None => format!("web: {tool}"),
        }
    } else {
        tool.to_string()
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(if text.chars().count() > DOING_MAX {
        let mut t: String = text.chars().take(DOING_MAX - 1).collect();
        t.push('…');
        t
    } else {
        text
    })
}

/// Whether a hook payload announces a tool call that starts now: Claude's PreToolUse; agy
/// only sends PostToolUse (`toolCall`).
pub fn is_tool_start(payload: &serde_json::Value) -> bool {
    payload.get("toolCall").is_some()
        || payload.get("hook_event_name").and_then(|v| v.as_str()) == Some("PreToolUse")
}

/// First line of a shell command without a leading `cd <dir> &&`.
fn shell_summary(cmd: &str) -> String {
    let mut line = cmd
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    while let Some(rest) = line.strip_prefix("cd ")
        && let Some((_, after)) = rest.split_once("&&")
    {
        line = after.trim();
    }
    line.to_string()
}

/// File path of an edit tool call in a hook payload (Claude `tool_input.file_path`, …).
pub fn edited_file(payload: &serde_json::Value) -> Option<String> {
    let tool = payload
        .get("tool_name")
        .or_else(|| payload.pointer("/toolCall/name"))
        .and_then(|v| v.as_str())?;
    if !crate::agents::is_edit_tool(tool) {
        return None;
    }
    let input = payload
        .get("tool_input")
        .or_else(|| payload.pointer("/toolCall/args"))?;
    [
        "file_path",
        "notebook_path",
        "path",
        "TargetFile",
        "AbsolutePath",
    ]
    .iter()
    .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
    .filter(|s| !s.is_empty())
    .map(str::to_string)
}

// ---- Effect executor ----

/// Run effect batches in order, forever.
pub async fn executor(shared: Shared, mut rx: UnboundedReceiver<Batch>) {
    while let Some((run_id, effects)) = rx.recv().await {
        for e in effects {
            execute(&shared, &run_id, e).await;
        }
    }
}

async fn execute(shared: &Shared, run_id: &str, effect: Effect) {
    match effect {
        Effect::CreateSession => {
            if let Err(e) = create_run_session(shared, run_id).await {
                dispatch(
                    shared,
                    run_id,
                    Event::Failed {
                        error: format!("could not create the worktree: {e:#}"),
                        fatal: true,
                    },
                );
            }
        }
        Effect::SpawnPane {
            pane_id,
            role,
            name,
            prompt,
        } => {
            let mut g = lock(shared);
            if let Err(e) = spawn_run_pane(shared, &mut g, run_id, &pane_id, role, &name, prompt) {
                dispatch_locked(
                    &mut g,
                    run_id,
                    Event::Failed {
                        error: format!("could not start {name}: {e:#}"),
                        fatal: false,
                    },
                );
            }
            g.changed();
        }
        Effect::SendPrompt { pane_id, text } => send_prompt(shared, run_id, &pane_id, text),
        Effect::AnswerDialog { pane_id, text } => {
            let text = format!("The user answered your question: {text}");
            let (tx, at_prompt) = {
                let g = lock(shared);
                let tx = g
                    .panes
                    .get(&pane_id)
                    .filter(|rt| rt.alive)
                    .and_then(|rt| rt.input.clone());
                // Only dismiss a dialog that is still open: Esc would interrupt a working
                // agent if the question is stale (e.g. answered in the pane, hook missed).
                let at_prompt = g
                    .state
                    .sessions
                    .iter()
                    .flat_map(|s| s.panes.iter())
                    .any(|p| p.id == pane_id && p.status == Status::Waiting);
                (tx, at_prompt)
            };
            match tx {
                Some(tx) if at_prompt => {
                    // Dismiss the dialog (Esc), then type the answer once the input box is back.
                    let _ = tx.send(b"\x1b".to_vec());
                    tokio::time::sleep(DIALOG_DISMISS_DELAY).await;
                    type_prompt(tx, &text);
                }
                _ => send_prompt(shared, run_id, &pane_id, text),
            }
        }
        Effect::KillPane { pane_id } => {
            let mut g = lock(shared);
            g.kill_pane(&pane_id);
            g.factory.pending_prompts.remove(&pane_id);
            if let Some((s, i)) = g.state.find_pane_mut(&pane_id) {
                s.panes[i].status = Status::Exited;
            }
            g.changed();
        }
        Effect::RetirePane { pane_id } => {
            let mut g = lock(shared);
            g.kill_pane(&pane_id);
            g.factory.pending_prompts.remove(&pane_id);
            g.factory.prompts_inflight.remove(&pane_id);
            if let Some((s, i)) = g.state.find_pane_mut(&pane_id) {
                s.panes.remove(i);
            }
            dlog!("run {run_id}: retired replaced pane {pane_id}");
            g.changed();
        }
        Effect::RunChecks => {
            tokio::spawn(run_checks(shared.clone(), run_id.to_string()));
        }
        Effect::RefreshDiff => {
            tokio::spawn(refresh_diff(shared.clone(), run_id.to_string()));
        }
        Effect::HashDiff => {
            tokio::spawn(hash_diff(shared.clone(), run_id.to_string()));
        }
        Effect::CreatePr { title, body, draft } => {
            tokio::spawn(create_pr(
                shared.clone(),
                run_id.to_string(),
                title,
                body,
                draft,
            ));
        }
        Effect::MergeLocal { title, body } => {
            tokio::spawn(merge_local(shared.clone(), run_id.to_string(), title, body));
        }
        Effect::Archive => {
            let sid = lock(shared)
                .state
                .run(run_id)
                .and_then(|r| r.session_id.clone());
            if let Some(sid) = sid {
                server::archive(shared, 0, sid, false).await;
            }
        }
        Effect::SynaReview {
            round,
            instructions,
        } => start_syna_round(shared, run_id, round, instructions, false),
        Effect::SynaCancel { review_id } => {
            syna_oneshot(shared, run_id, syna::cancel_req(&review_id), false).await
        }
        Effect::SynaArchive { review_id } => {
            syna_oneshot(shared, run_id, syna::archive_req(&review_id), true).await
        }
    }
}

// ---- syna reviewer ----

fn syna_cfg(cfg: &Config) -> SynaCfg {
    SynaCfg {
        socket: syna::default_socket(),
        start_cmd: Some(cfg.factory.syna_daemon_command().to_string()),
        timing: syna::Timing::default(),
    }
}

fn syna_lock(g: &mut Inner, run_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    g.factory
        .syna_locks
        .entry(run_id.to_string())
        .or_default()
        .clone()
}

/// Have syna review `round` of a run in a background task (replacing the run's previous
/// watcher). `attach`: after a daemon restart, wait for the iteration already in flight
/// instead of starting a new one.
fn start_syna_round(shared: &Shared, run_id: &str, round: u8, instructions: String, attach: bool) {
    let mut g = lock(shared);
    let Some(run) = g.state.run(run_id) else {
        return;
    };
    let review_id = run.syna.review_id.clone();
    let iteration = if attach { run.syna.iteration } else { None };
    let run_base = run.base.clone();
    let Some((workdir, _, place_base, _)) = run_place(&mut g, run_id) else {
        dispatch_locked(
            &mut g,
            run_id,
            Event::SynaFailed {
                round,
                error: "the run has no worktree for syna to review".into(),
            },
        );
        return;
    };
    let base = if run_base.trim().is_empty() {
        place_base
    } else {
        run_base
    };
    let req = RoundReq {
        client_ref: run_id.to_string(),
        base,
        workdir: workdir.display().to_string(),
        debate_rounds: g.config.factory.syna_debate_rounds,
        instructions,
        review_id,
        attach,
        iteration,
    };
    let cfg = syna_cfg(&g.config);
    let serial = syna_lock(&mut g, run_id);
    if let Some((_, old)) = g.factory.syna_watchers.remove(run_id) {
        old.abort();
    }
    g.factory.syna_gen += 1;
    let generation = g.factory.syna_gen;
    let task = tokio::spawn(syna_round(
        shared.clone(),
        run_id.to_string(),
        round,
        cfg,
        req,
        serial,
        generation,
    ));
    g.factory
        .syna_watchers
        .insert(run_id.to_string(), (generation, task.abort_handle()));
}

/// One syna round: submit/rereview (or reattach), stream progress into the run, then
/// dispatch the result if the run is still waiting for it.
async fn syna_round(
    shared: Shared,
    run_id: String,
    round: u8,
    cfg: SynaCfg,
    req: RoundReq,
    serial: Arc<tokio::sync::Mutex<()>>,
    generation: u64,
) {
    let mut guard = Some(serial.lock_owned().await);
    let outcome = {
        let (sh, rid, cfg2) = (shared.clone(), run_id.clone(), cfg.clone());
        let mut on = move |ev: RoundEvent| match ev {
            RoundEvent::Submitted {
                review_id,
                iteration,
            } => {
                // The review exists now: later cancels/archives may go ahead.
                guard.take();
                let finished = lock(&sh)
                    .state
                    .run(&rid)
                    .is_none_or(|r| r.stage.is_finished());
                if finished {
                    // The run ended before syna answered: nothing will archive it later.
                    let cfg2 = cfg2.clone();
                    tokio::spawn(async move {
                        if let Err(e) = syna::oneshot(&cfg2, syna::archive_req(&review_id)).await {
                            dlog!("archiving syna review {review_id} failed: {e:#}");
                        }
                    });
                } else {
                    dispatch(
                        &sh,
                        &rid,
                        Event::SynaSubmitted {
                            round,
                            review_id,
                            iteration,
                        },
                    );
                }
            }
            RoundEvent::Progress(line) => {
                dispatch(&sh, &rid, Event::SynaProgress { line });
            }
        };
        syna::run_round(&cfg, &req, &mut on).await
    };
    let ev = match outcome {
        syna::Outcome::Done { verdict, findings } => Event::SynaDone {
            round,
            verdict,
            findings,
        },
        syna::Outcome::Failed(error) => Event::SynaFailed { round, error },
    };
    let mut g = lock(&shared);
    if g.factory
        .syna_watchers
        .get(&run_id)
        .is_some_and(|(x, _)| *x == generation)
    {
        g.factory.syna_watchers.remove(&run_id);
    }
    let waiting = g
        .state
        .run(&run_id)
        .is_some_and(|r| r.stage == Stage::Review && r.review_round == round);
    if waiting {
        dispatch_locked(&mut g, &run_id, ev);
    } else {
        dlog!("run {run_id}: syna result for round {round} dropped (the run moved on)");
    }
}

/// Cancel or archive a run's syna review: stop its watcher, then send the request in the
/// background (failures are only logged).
async fn syna_oneshot(shared: &Shared, run_id: &str, req: serde_json::Value, last: bool) {
    let (cfg, serial) = {
        let mut g = lock(shared);
        if let Some((_, old)) = g.factory.syna_watchers.remove(run_id) {
            old.abort();
        }
        let serial = syna_lock(&mut g, run_id);
        if last {
            g.factory.syna_locks.remove(run_id);
        }
        let mut cfg = syna_cfg(&g.config);
        // Keep the executor's wait for the next request short if syna hangs.
        cfg.timing.request_timeout = Duration::from_secs(10);
        (cfg, serial)
    };
    // Waits only for an aborted watcher to let go, not for any I/O.
    let guard = serial.lock_owned().await;
    let run_id = run_id.to_string();
    tokio::spawn(async move {
        let kind = req["type"].as_str().unwrap_or("request").to_string();
        let r = syna::oneshot(&cfg, req).await;
        drop(guard);
        if let Err(e) = r {
            dlog!("run {run_id}: syna {kind} failed: {e:#}");
        }
    });
}

/// A syna round that should be running but was never submitted (no iteration yet).
fn syna_stranded(r: &Run) -> bool {
    r.stage == Stage::Review
        && r.reviewer == RunReviewer::Syna
        && r.blocker.is_none()
        && r.syna.error.is_none()
        && r.syna.round == r.review_round
        && r.diff_check.is_none()
        && r.syna.iteration.is_none()
}

/// After a daemon restart: reattach the runs syna was reviewing (never submits a second
/// review; syna resumes interrupted iterations itself).
pub fn reattach_syna(shared: &Shared) {
    let runs: Vec<(Id, u8, String)> = {
        let g = lock(shared);
        g.state
            .runs
            .iter()
            .filter(|r| {
                r.stage == Stage::Review
                    && r.reviewer == RunReviewer::Syna
                    && r.blocker.is_none()
                    && r.syna.error.is_none()
                    && r.syna.round == r.review_round
                    && r.diff_check.is_none()
                    && (!r.paused || r.syna.iteration.is_some())
            })
            .map(|r| {
                (
                    r.id.clone(),
                    r.review_round,
                    prompts::syna_instructions(r, r.syna.full),
                )
            })
            .collect()
    };
    for (id, round, instructions) in runs {
        dlog!("run {id}: reattaching to its syna review (round {round})");
        start_syna_round(shared, &id, round, instructions, true);
    }
}

/// Type a prompt into a pane, resuming the pane with it if it isn't running.
fn send_prompt(shared: &Shared, run_id: &str, pane_id: &str, text: String) {
    let mut g = lock(shared);
    // From here the prompt is typed or handed to the (re)start under this same lock, and the
    // pane's readiness takes over from the in-flight mark.
    if let Some(n) = g.factory.prompts_inflight.get_mut(pane_id) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            g.factory.prompts_inflight.remove(pane_id);
        }
    }
    let tx = g
        .panes
        .get_mut(pane_id)
        .filter(|rt| rt.alive)
        .and_then(|rt| {
            // Not ready for another prompt until the agent's hook for this one arrives.
            rt.await_hook();
            rt.input.clone()
        });
    match tx {
        Some(tx) => type_prompt(tx, &text),
        None => {
            // Not running (killed at the gate, crashed, daemon restart): resume it with the
            // prompt as its initial prompt.
            if g.state.find_pane_mut(pane_id).is_none() {
                dlog!("prompt for unknown pane {pane_id} dropped");
                return;
            }
            let shown: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let shown: String = shown.chars().take(300).collect();
            g.factory.pending_prompts.insert(pane_id.to_string(), text);
            if let Err(e) = pty::spawn(shared, &mut g, pane_id) {
                // Don't leave the pane looking busy for a prompt that will never be typed.
                g.factory.pending_prompts.remove(pane_id);
                dispatch_locked(
                    &mut g,
                    run_id,
                    Event::Failed {
                        error: format!(
                            "could not resume a pane: {e:#} (its prompt was not delivered: {})",
                            shown
                        ),
                        fatal: false,
                    },
                );
            }
            g.changed();
        }
    }
}

/// Type text into a PTY as a bracketed paste, then press Enter (separately: typed in one
/// burst, the Enter can land before the agent's input box has taken the text).
pub(crate) fn type_prompt(tx: std::sync::mpsc::Sender<Vec<u8>>, text: &str) {
    // No ESC or other control characters except newline and tab: text from outside (`mimir
    // send`) must not end the paste early or reach the agent as keystrokes.
    let clean: String = text
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    let mut buf = b"\x1b[200~".to_vec();
    buf.extend_from_slice(clean.as_bytes());
    buf.extend_from_slice(b"\x1b[201~");
    let _ = tx.send(buf);
    tokio::spawn(async move {
        tokio::time::sleep(SUBMIT_DELAY).await;
        let _ = tx.send(b"\r".to_vec());
    });
}

/// Create the run's worktree and session (no panes yet). An in-place run gets no
/// worktree: its panes run in the project folder.
async fn create_run_session(shared: &Shared, run_id: &str) -> anyhow::Result<()> {
    let (project, title, config, in_place) = {
        let g = lock(shared);
        let run = g
            .state
            .run(run_id)
            .ok_or_else(|| anyhow::anyhow!("run vanished"))?;
        if run
            .session_id
            .as_ref()
            .is_some_and(|s| g.state.session(s).is_some())
        {
            return Ok(());
        }
        let p = g
            .state
            .project(&run.project_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("project is missing"))?;
        (p, run.title.clone(), g.config.clone(), run.in_place)
    };
    let wt: Option<Worktree> = if in_place {
        None
    } else {
        let name = naming::generate(&config, &title).await;
        Some(server::make_worktree(shared, &project, &name, None).await?)
    };
    let mut g = lock(shared);
    let session = Session {
        id: new_id(),
        project_id: project.id.clone(),
        title,
        worktree: wt,
        panes: vec![],
        created_at: now_secs(),
        archived: false,
        run_id: Some(run_id.to_string()),
        hub: None,
    };
    let sid = session.id.clone();
    g.state.sessions.push(session);
    if let Some(r) = g.state.run_mut(run_id) {
        r.session_id = Some(sid);
    }
    g.changed();
    Ok(())
}

/// Create (if needed) and start an agent pane in the run's session.
fn spawn_run_pane(
    shared: &Shared,
    g: &mut Inner,
    run_id: &str,
    pane_id: &str,
    role: Role,
    name: &str,
    prompt: String,
) -> anyhow::Result<()> {
    let sid = g
        .state
        .run(run_id)
        .and_then(|r| r.session_id.clone())
        .ok_or_else(|| anyhow::anyhow!("the run has no session"))?;
    let agent = g.config.factory.agent.clone();
    let s = g
        .state
        .session(&sid)
        .ok_or_else(|| anyhow::anyhow!("the run's session is missing"))?;
    let cwd: PathBuf = g
        .state
        .project(&s.project_id)
        .map(|p| s.cwd(p))
        .ok_or_else(|| anyhow::anyhow!("the run's project is missing"))?;
    if !s.panes.iter().any(|p| p.id == pane_id) {
        let pane = Pane {
            id: pane_id.to_string(),
            kind: PaneKind::Agent {
                agent,
                agent_session_id: None,
            },
            cwd,
            title: name.to_string(),
            status: Status::Idle,
            last_output: 0,
            context_tokens: None,
            tokens: Default::default(),
            command: None,
        };
        g.state.session_mut(&sid).unwrap().panes.push(pane);
    }
    dlog!(
        "run {run_id}: starting {} pane {pane_id} ({name})",
        role.label()
    );
    g.factory
        .pending_prompts
        .insert(pane_id.to_string(), prompt);
    pty::spawn(shared, g, pane_id)
}

// ---- Git helpers, checks, diff stats, PR ----

async fn cmd_output(dir: &Path, prog: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = tokio::process::Command::new(prog)
        .current_dir(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = if err.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout)
        } else {
            err
        };
        anyhow::bail!(
            "{prog} {} failed: {}",
            args.first().copied().unwrap_or(""),
            err.trim()
        )
    }
}

/// Worktree, branch, base and project name of a run. An in-place run (no worktree) works
/// in the project folder, on its base branch.
fn run_place(g: &mut Inner, run_id: &str) -> Option<(PathBuf, String, String, String)> {
    let run = g.state.run(run_id)?;
    let project_id = run.project_id.clone();
    let wt = run
        .session_id
        .as_deref()
        .and_then(|s| g.state.session(s))
        .and_then(|s| s.worktree.clone());
    let Some(wt) = wt else {
        if !run.in_place {
            return None;
        }
        let base = run.base.clone();
        let project = g.state.project(&project_id)?;
        return Some((
            project.path.clone(),
            base.clone(),
            base,
            project.name.clone(),
        ));
    };
    let project_name = g
        .state
        .project(&project_id)
        .map(|p| p.name.clone())
        .unwrap_or_default();
    let base = base_for_project(g, &project_id);
    Some((wt.path, wt.branch, base, project_name))
}

/// The commit to diff against: merge-base of the base branch and HEAD (or origin/<base>).
async fn diff_base(wt: &Path, base: &str) -> String {
    for b in [base.to_string(), format!("origin/{base}")] {
        if let Ok(mb) = cmd_output(wt, "git", &["merge-base", &b, "HEAD"]).await {
            let mb = mb.trim().to_string();
            if !mb.is_empty() {
                return mb;
            }
        }
    }
    "HEAD".into()
}

/// Changed files vs `from` (tracked changes plus untracked files).
async fn changed_files(wt: &Path, from: &str) -> Vec<String> {
    let mut files: Vec<String> = cmd_output(wt, "git", &["diff", "--name-only", from])
        .await
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    for f in untracked(wt).await {
        if !files.contains(&f) {
            files.push(f);
        }
    }
    files
}

async fn untracked(wt: &Path) -> Vec<String> {
    cmd_output(wt, "git", &["ls-files", "--others", "--exclude-standard"])
        .await
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Parse `git diff --numstat` output into file -> (added, removed). Binary files count 0.
pub fn parse_numstat(out: &str) -> HashMap<String, (u32, u32)> {
    let mut m = HashMap::new();
    for line in out.lines() {
        let mut it = line.splitn(3, '\t');
        let (Some(a), Some(d), Some(f)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        m.insert(
            f.to_string(),
            (a.parse().unwrap_or(0), d.parse().unwrap_or(0)),
        );
    }
    m
}

/// Kick off live diff refreshes (from the 500ms ticker): every `LIVE_DIFF_EVERY` for each
/// unpaused run in Build or Review.
pub fn live_diffs(g: &mut Inner, shared: &Shared) {
    let now = Instant::now();
    let live: Vec<Id> = g
        .state
        .runs
        .iter()
        .filter(|r| matches!(r.stage, Stage::Build | Stage::Review) && !r.paused)
        .map(|r| r.id.clone())
        .collect();
    let rt = &mut g.factory;
    rt.diff_last.retain(|id, _| live.contains(id));
    for id in live {
        if rt.diff_inflight.contains_key(&id)
            || rt
                .diff_last
                .get(&id)
                .is_some_and(|t| now.duration_since(*t) < LIVE_DIFF_EVERY)
        {
            continue;
        }
        rt.diff_last.insert(id.clone(), now);
        tokio::spawn(refresh_diff(shared.clone(), id));
    }
}

/// Recompute a run's diff stats and file attribution. Never overlaps for one run: a
/// refresh asked for while one is running makes that one do another pass.
async fn refresh_diff(shared: Shared, run_id: String) {
    {
        let mut g = lock(&shared);
        if let Some(again) = g.factory.diff_inflight.get_mut(&run_id) {
            *again = true;
            return;
        }
        g.factory.diff_inflight.insert(run_id.clone(), false);
    }
    loop {
        refresh_diff_once(&shared, &run_id).await;
        let mut g = lock(&shared);
        if g.factory.diff_inflight.get(&run_id) == Some(&true) {
            g.factory.diff_inflight.insert(run_id.clone(), false);
            continue;
        }
        g.factory.diff_inflight.remove(&run_id);
        break;
    }
}

/// Where changed files of a run belong (see `attribute`).
#[derive(Debug, Default, PartialEq)]
pub struct Attribution {
    /// Per worker (same order as `run.workers`): changed files not yet in its
    /// `files_touched` that belong to it.
    pub new_files: Vec<Vec<String>>,
    /// Changed files no worker owns.
    pub unattributed: Vec<String>,
}

/// Attribute changed files to workers: a file a worker already touched is its; else it
/// goes to the worker whose task plans it (`Task::files`), exactly or as a directory
/// prefix (`dir/`, `dir`, or a `dir/**` glob). The longest matching entry wins; ties go
/// to the first worker.
pub fn attribute(run: &Run, changed: &[String]) -> Attribution {
    let mut out = Attribution {
        new_files: vec![vec![]; run.workers.len()],
        unattributed: vec![],
    };
    for f in changed {
        if run.workers.iter().any(|w| w.files_touched.contains(f)) {
            continue;
        }
        let mut best: Option<(usize, usize)> = None; // (worker index, entry length)
        for (wi, w) in run.workers.iter().enumerate() {
            let entries = run
                .tasks
                .iter()
                .filter(|t| t.worker.as_deref() == Some(w.id.as_str()))
                .flat_map(|t| t.files.iter());
            for e in entries {
                if let Some(len) = plan_match(e, f)
                    && best.is_none_or(|(_, l)| len > l)
                {
                    best = Some((wi, len));
                }
            }
        }
        match best {
            Some((wi, _)) => out.new_files[wi].push(f.clone()),
            None => out.unattributed.push(f.clone()),
        }
    }
    out
}

/// How specifically a planned file entry matches a changed path (None: no match).
fn plan_match(entry: &str, file: &str) -> Option<usize> {
    let e = entry.trim().trim_start_matches("./");
    // A glob: match on the directory part before the first wildcard.
    let e = match e.find(['*', '?', '[']) {
        Some(i) => &e[..i],
        None => e,
    };
    if e.is_empty() {
        return None;
    }
    if file == e {
        return Some(e.len());
    }
    let dir = e.trim_end_matches('/');
    let under = !dir.is_empty()
        && file.len() > dir.len()
        && file.starts_with(dir)
        && file.as_bytes()[dir.len()] == b'/';
    under.then_some(dir.len())
}

/// Streaming 64-bit FNV-1a.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Fnv(0xcbf29ce484222325)
    }
    fn feed(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
    /// One untracked file: name, a 0 byte, the content, then the content length (u64 LE).
    /// Content is streamed, so large files are never held in memory. A read error is
    /// folded into the hash rather than treated as empty content.
    fn file(&mut self, name: &str, mut content: impl std::io::Read) {
        self.feed(name.as_bytes());
        self.feed(&[0]);
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            match content.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.feed(&buf[..n]);
                    total += n as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.feed(format!("\0unreadable:{:?}", e.kind()).as_bytes());
                    break;
                }
            }
        }
        self.feed(&total.to_le_bytes());
    }
    fn finish(&self) -> String {
        format!("{:016x}", self.0)
    }
}

/// In-memory form of the fingerprint `hash_worktree` computes (64-bit FNV-1a, stable across
/// daemon restarts since it is persisted with the run).
#[cfg(test)]
fn diff_fingerprint(diff: &[u8], untracked: &[(String, Vec<u8>)]) -> String {
    let mut h = Fnv::new();
    h.feed(diff);
    for (name, content) in untracked {
        h.file(name, content.as_slice());
    }
    h.finish()
}

/// Fingerprint the run's worktree (tracked diff + untracked files) and report it. `None`
/// when any part could not be listed, so the review round proceeds.
async fn hash_diff(shared: Shared, run_id: String) {
    let place = run_place(&mut lock(&shared), &run_id);
    let hash = match place {
        None => None,
        Some((wt, _, base, _)) => hash_worktree(wt, base).await,
    };
    dlog!("run {run_id}: diff fingerprint {hash:?}");
    dispatch(&shared, &run_id, Event::DiffHashed { hash });
}

async fn git_stdout(wt: &Path, args: &[&str]) -> Option<Vec<u8>> {
    tokio::process::Command::new("git")
        .current_dir(wt)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| o.stdout)
}

async fn hash_worktree(wt: PathBuf, base: String) -> Option<String> {
    let from = diff_base(&wt, &base).await;
    let diff = git_stdout(&wt, &["diff", "--binary", &from]).await?;
    let listing = git_stdout(&wt, &["ls-files", "-z", "--others", "--exclude-standard"]).await?;
    let mut names: Vec<Vec<u8>> = listing
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    names.sort();
    tokio::task::spawn_blocking(move || {
        use std::os::unix::ffi::OsStrExt;
        let mut h = Fnv::new();
        h.feed(&diff);
        for n in names {
            let path = wt.join(std::ffi::OsStr::from_bytes(&n));
            let name = String::from_utf8_lossy(&n);
            match std::fs::File::open(&path) {
                Ok(f) => h.file(&name, std::io::BufReader::new(f)),
                Err(e) => h.file(&name, FailedRead(e.kind())),
            }
        }
        h.finish()
    })
    .await
    .ok()
}

/// A reader that fails at once (an untracked file that could not be opened).
struct FailedRead(std::io::ErrorKind);

impl std::io::Read for FailedRead {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(self.0.into())
    }
}

/// After a daemon restart: re-request the diff fingerprint of runs waiting on one.
pub fn recheck_diffs(shared: &Shared) {
    let g = lock(shared);
    for r in &g.state.runs {
        if r.stage == Stage::Review && r.diff_check.is_some() {
            let _ = g.factory.tx.send((r.id.clone(), vec![Effect::HashDiff]));
        }
    }
}

async fn refresh_diff_once(shared: &Shared, run_id: &str) {
    let place = run_place(&mut lock(shared), run_id);
    let Some((wt, _, base, _)) = place else {
        return;
    };
    let from = diff_base(&wt, &base).await;
    let mut stats = parse_numstat(
        &cmd_output(&wt, "git", &["diff", "--numstat", &from])
            .await
            .unwrap_or_default(),
    );
    for f in untracked(&wt).await {
        let lines = std::fs::read(wt.join(&f))
            .map(|b| b.iter().filter(|c| **c == b'\n').count() as u32)
            .unwrap_or(0);
        stats.entry(f).or_insert((lines, 0));
    }
    let mut files: Vec<String> = stats.keys().cloned().collect();
    files.sort();
    // Modification times, to find each worker's latest file (deleted files have none).
    let mtimes: HashMap<String, std::time::SystemTime> = files
        .iter()
        .filter_map(|f| {
            let m = std::fs::metadata(wt.join(f))
                .and_then(|m| m.modified())
                .ok()?;
            Some((f.clone(), m))
        })
        .collect();
    let mut g = lock(shared);
    let Some(run) = g.state.run_mut(run_id) else {
        return;
    };
    let att = attribute(run, &files);
    let mut changed = false;
    for (w, new) in run.workers.iter_mut().zip(att.new_files) {
        if !new.is_empty() {
            w.files_touched.extend(new);
            changed = true;
        }
        let d = w
            .files_touched
            .iter()
            .filter_map(|f| stats.get(f))
            .fold((0, 0), |acc, (a, r)| (acc.0 + a, acc.1 + r));
        if w.diff != d {
            w.diff = d;
            changed = true;
        }
        let latest = w
            .files_touched
            .iter()
            .filter_map(|f| mtimes.get(f).map(|t| (t, f)))
            .max_by_key(|(t, _)| **t)
            .map(|(_, f)| f.clone());
        if let Some(f) = latest
            && w.last_file != f
        {
            w.last_file = f;
            changed = true;
        }
    }
    let other = att
        .unattributed
        .iter()
        .filter_map(|f| stats.get(f))
        .fold((att.unattributed.len() as u32, 0, 0), |acc, (a, r)| {
            (acc.0, acc.1 + a, acc.2 + r)
        });
    if run.unattributed != other {
        run.unattributed = other;
        changed = true;
    }
    if changed {
        g.changed();
    }
}

/// Run a shell command in the worktree; (passed, last lines of output).
async fn run_shell(wt: &Path, cmd: &str) -> (bool, String) {
    let fut = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(wt)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(CHECK_TIMEOUT, fut).await {
        Err(_) => (
            false,
            format!("timed out after {} min", CHECK_TIMEOUT.as_secs() / 60),
        ),
        Ok(Err(e)) => (false, format!("could not run: {e}")),
        Ok(Ok(out)) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let tail: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            let tail = tail[tail.len().saturating_sub(3)..].join(" | ");
            (out.status.success(), tail.chars().take(300).collect())
        }
    }
}

async fn run_checks(shared: Shared, run_id: String) {
    let (place, test_cmd, lint_cmd, mig_re) = {
        let mut g = lock(&shared);
        let place = run_place(&mut g, &run_id);
        let name = place.as_ref().map(|p| p.3.clone()).unwrap_or_default();
        let f = &g.config.factory;
        let t = (
            f.test_cmd(&name),
            f.lint_cmd(&name),
            f.migration_regex.clone(),
        );
        // Show the command checks as running.
        if let Some(run) = g.state.run_mut(&run_id) {
            for c in run.checks.iter_mut() {
                let configured = match c.kind {
                    CheckKind::Tests => t.0.is_some(),
                    CheckKind::Lint => t.1.is_some(),
                    CheckKind::Migration => true,
                    _ => false,
                };
                if configured && c.state == CheckState::Pending {
                    c.state = CheckState::Running;
                }
            }
        }
        g.changed();
        (place, t.0, t.1, t.2)
    };
    let Some((wt, _, base, _)) = place else {
        dispatch(
            &shared,
            &run_id,
            Event::Log {
                who: "mimir".into(),
                text: "checks skipped: the run has no worktree".into(),
            },
        );
        return;
    };
    let mut checks = vec![];
    for (kind, cmd) in [(CheckKind::Tests, test_cmd), (CheckKind::Lint, lint_cmd)] {
        let check = match cmd {
            None => Check {
                kind,
                state: CheckState::Skipped,
                detail: "not configured".into(),
            },
            Some(cmd) => {
                let (ok, tail) = run_shell(&wt, &cmd).await;
                let state = if ok {
                    CheckState::Pass
                } else {
                    CheckState::Fail
                };
                Check {
                    kind,
                    state,
                    detail: if tail.is_empty() { cmd } else { tail },
                }
            }
        };
        checks.push(check);
    }
    let from = diff_base(&wt, &base).await;
    let files = changed_files(&wt, &from).await;
    let migration = match regex::Regex::new(&mig_re) {
        Err(e) => Check {
            kind: CheckKind::Migration,
            state: CheckState::Skipped,
            detail: format!("bad migration_regex: {e}"),
        },
        Ok(re) => {
            let hits: Vec<&String> = files.iter().filter(|f| re.is_match(f)).collect();
            if hits.is_empty() {
                Check {
                    kind: CheckKind::Migration,
                    state: CheckState::Pass,
                    detail: "no migrations".into(),
                }
            } else {
                let list: Vec<&str> = hits.iter().map(|s| s.as_str()).collect();
                Check {
                    kind: CheckKind::Migration,
                    state: CheckState::Warn,
                    detail: list.join(", "),
                }
            }
        }
    };
    checks.push(migration);
    dispatch(&shared, &run_id, Event::ChecksDone { checks });
}

fn shell_words(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            let safe = !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c));
            if safe {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The commands that create the PR (run in the worktree). `existing_pr`: the run landed
/// before (a follow-up round): only commit and push to the PR's branch.
pub fn pr_commands(
    branch: &str,
    base: &str,
    title: &str,
    body: &str,
    draft: bool,
    existing_pr: bool,
) -> Vec<Vec<String>> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let mut cmds = vec![
        s(&["git", "add", "-A"]),
        s(&["git", "commit", "-m", title]),
        s(&["git", "push", "-u", "origin", branch]),
    ];
    if !existing_pr {
        let mut gh = s(&[
            "gh", "pr", "create", "--base", base, "--head", branch, "--title", title, "--body",
            body,
        ]);
        if draft {
            gh.push("--draft".into());
        }
        cmds.push(gh);
    }
    cmds
}

async fn create_pr(shared: Shared, run_id: String, title: String, body: String, draft: bool) {
    let (place, in_place, existing) = {
        let mut g = lock(&shared);
        let run = g.state.run(&run_id);
        let in_place = run.is_some_and(|r| r.in_place);
        // Landing again after a follow-up: push to the PR that already exists.
        let existing = run.and_then(|r| r.pr_url.clone());
        (run_place(&mut g, &run_id), in_place, existing)
    };
    if in_place {
        let error = "this run works in place on the project folder's branch: it lands as a local commit, not a PR";
        dispatch(
            &shared,
            &run_id,
            Event::PrFailed {
                error: error.into(),
            },
        );
        return;
    }
    let Some((wt, branch, base, _)) = place else {
        dispatch(
            &shared,
            &run_id,
            Event::PrFailed {
                error: "the run has no worktree".into(),
            },
        );
        return;
    };
    let cmds = pr_commands(&branch, &base, &title, &body, draft, existing.is_some());
    if dry_run() {
        for c in &cmds {
            let mut shown = c.clone();
            if let Some(i) = shown.iter().position(|a| a == "--body") {
                let lines = body.lines().count();
                shown[i + 1] = format!("<body: {lines} line(s)>");
            }
            let line = format!("dry run: {}", shell_words(&shown));
            dlog!("run {run_id}: {line} (in {})", wt.display());
            dispatch(
                &shared,
                &run_id,
                Event::Log {
                    who: "mimir".into(),
                    text: line,
                },
            );
        }
        dispatch(&shared, &run_id, Event::PrCreated { url: existing });
        return;
    }
    let mut url = existing;
    for c in &cmds {
        let args: Vec<&str> = c[1..].iter().map(String::as_str).collect();
        if c[1] == "commit" {
            // Nothing staged (e.g. already committed by hand): skip the commit.
            let staged = cmd_output(&wt, "git", &["diff", "--cached", "--quiet"])
                .await
                .is_err();
            if !staged {
                continue;
            }
        }
        dlog!(
            "run {run_id}: {}",
            shell_words(
                &c.iter()
                    .filter(|a| *a != &body)
                    .cloned()
                    .collect::<Vec<_>>()
            )
        );
        match cmd_output(&wt, &c[0], &args).await {
            Ok(out) => {
                if c[0] == "gh" {
                    url = out
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .map(|l| l.trim().to_string());
                }
            }
            Err(e) => {
                dispatch(
                    &shared,
                    &run_id,
                    Event::PrFailed {
                        error: format!("{e:#}"),
                    },
                );
                return;
            }
        }
    }
    dispatch(&shared, &run_id, Event::PrCreated { url });
}

/// The commands that commit the run's work in its worktree before a local merge.
/// The commit is skipped at run time when nothing is staged.
pub fn merge_commit_commands(title: &str, body: &str) -> Vec<Vec<String>> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let mut commit = s(&["git", "commit", "-m", title]);
    if !body.trim().is_empty() {
        commit.extend(s(&["-m", body]));
    }
    vec![s(&["git", "add", "-A"]), commit]
}

/// The merge of `branch` into the base, run where the base is checked out.
pub fn merge_command(branch: &str, title: &str) -> Vec<String> {
    ["git", "merge", "--no-ff", "-m", title, branch]
        .iter()
        .map(|x| x.to_string())
        .collect()
}

/// Fast-forward a base that isn't checked out anywhere (`old` guards against a race).
pub fn fast_forward_command(base: &str, new: &str, old: &str) -> Vec<String> {
    let r = format!("refs/heads/{base}");
    ["git", "update-ref", r.as_str(), new, old]
        .iter()
        .map(|x| x.to_string())
        .collect()
}

/// Where `branch` is checked out, from `git worktree list --porcelain`.
pub fn checkout_of(porcelain: &str, branch: &str) -> Option<PathBuf> {
    let want = format!("branch refs/heads/{branch}");
    let mut dir: Option<&str> = None;
    for line in porcelain.lines() {
        if let Some(d) = line.strip_prefix("worktree ") {
            dir = Some(d);
        } else if line.is_empty() {
            dir = None;
        } else if line == want {
            return dir.map(PathBuf::from);
        }
    }
    None
}

async fn merge_local(shared: Shared, run_id: String, title: String, body: String) {
    let place = run_place(&mut lock(&shared), &run_id);
    let Some((wt, branch, project_base, _)) = place else {
        dispatch(
            &shared,
            &run_id,
            Event::MergeFailed {
                error: "the run has no worktree".into(),
            },
        );
        return;
    };
    // The base shown to the user when the run was created wins over a recomputed one.
    let base = lock(&shared)
        .state
        .run(&run_id)
        .map(|r| r.base.trim().to_string())
        .filter(|b| !b.is_empty())
        .unwrap_or(project_base);
    let log = |text: String| {
        dlog!("run {run_id}: {text}");
        dispatch(
            &shared,
            &run_id,
            Event::Log {
                who: "mimir".into(),
                text,
            },
        );
    };

    if lock(&shared).state.run(&run_id).is_some_and(|r| r.in_place) {
        let ev = match commit_in_place(&wt, &title, &body, dry_run(), &log).await {
            Ok(commit) => Event::Merged { into: base, commit },
            Err(error) => Event::MergeFailed { error },
        };
        dispatch(&shared, &run_id, ev);
        return;
    }

    if dry_run() {
        for c in &merge_commit_commands(&title, &body) {
            let mut shown = c.clone();
            if !body.trim().is_empty() && shown.last() == Some(&body) {
                let n = shown.len();
                shown[n - 1] = format!("<body: {} line(s)>", body.lines().count());
            }
            log(format!(
                "dry run: {} (in {})",
                shell_words(&shown),
                wt.display()
            ));
        }
        let porcelain = cmd_output(&wt, "git", &["worktree", "list", "--porcelain"]).await;
        match porcelain
            .as_deref()
            .ok()
            .and_then(|p| checkout_of(p, &base))
        {
            Some(d) => log(format!(
                "dry run: {} (in {})",
                shell_words(&merge_command(&branch, &title)),
                d.display()
            )),
            None => log(format!(
                "dry run: {}",
                shell_words(&fast_forward_command(
                    &base,
                    &format!("<{branch}>"),
                    &format!("<{base}>")
                ))
            )),
        }
        dispatch(
            &shared,
            &run_id,
            Event::Merged {
                into: base,
                commit: None,
            },
        );
        return;
    }

    let ev = match land_locally(&wt, &branch, &base, &title, &body, &log).await {
        Ok(Landing::Landed(commit)) => Event::Merged { into: base, commit },
        Ok(Landing::BaseMoved) => Event::BaseMoved,
        Err(error) => Event::MergeFailed { error },
    };
    dispatch(&shared, &run_id, ev);
}

/// Land an in-place run: commit its work in the project folder `dir` on the checked-out
/// branch (skipped when nothing is staged after `git add -A`). No merge: the work is
/// already on that branch. Returns the new short HEAD sha (None in a dry run).
async fn commit_in_place(
    dir: &Path,
    title: &str,
    body: &str,
    dry: bool,
    log: &(dyn Fn(String) + Sync),
) -> Result<Option<String>, String> {
    let err = |e: anyhow::Error| format!("{e:#}");
    for c in &merge_commit_commands(title, body) {
        if dry {
            let mut shown = c.clone();
            if !body.trim().is_empty() && shown.last().map(String::as_str) == Some(body) {
                let n = shown.len();
                shown[n - 1] = format!("<body: {} line(s)>", body.lines().count());
            }
            log(format!(
                "dry run: {} (in {})",
                shell_words(&shown),
                dir.display()
            ));
            continue;
        }
        let args: Vec<&str> = c[1..].iter().map(String::as_str).collect();
        if c[1] == "commit"
            && cmd_output(dir, "git", &["diff", "--cached", "--quiet"])
                .await
                .is_ok()
        {
            continue;
        }
        dlog!(
            "{} (in {})",
            shell_words(&c.iter().filter(|a| *a != body).cloned().collect::<Vec<_>>()),
            dir.display()
        );
        cmd_output(dir, &c[0], &args).await.map_err(err)?;
    }
    if dry {
        return Ok(None);
    }
    Ok(cmd_output(dir, "git", &["rev-parse", "--short", "HEAD"])
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

/// What landing a run's branch did.
#[derive(Debug, PartialEq)]
pub enum Landing {
    /// `base` now contains the branch (its new short sha, if readable).
    Landed(Option<String>),
    /// The branch does not contain `base` (it moved on): merge it in first.
    BaseMoved,
}

/// Land the run's branch on `base` locally: commit the worktree `wt` (if anything is
/// staged after `git add -A`), then, if the branch contains `base` (so nothing can
/// conflict), merge it with `--no-ff` where `base` is checked out, or fast-forward `base`
/// if it isn't checked out anywhere. A checkout with unrelated uncommitted changes is fine:
/// git itself refuses before touching anything if the merge would overwrite them.
async fn land_locally(
    wt: &Path,
    branch: &str,
    base: &str,
    title: &str,
    body: &str,
    log: &(dyn Fn(String) + Sync),
) -> Result<Landing, String> {
    let err = |e: anyhow::Error| format!("{e:#}");
    // 1. Commit the run's work in its worktree (skip the commit if nothing is staged).
    for c in &merge_commit_commands(title, body) {
        let args: Vec<&str> = c[1..].iter().map(String::as_str).collect();
        if c[1] == "commit"
            && cmd_output(wt, "git", &["diff", "--cached", "--quiet"])
                .await
                .is_ok()
        {
            continue;
        }
        dlog!(
            "{}",
            shell_words(&c.iter().filter(|a| *a != body).cloned().collect::<Vec<_>>())
        );
        cmd_output(wt, &c[0], &args).await.map_err(err)?;
    }

    // 2. The base moved on: the orchestrator merges it in (and resolves conflicts) first.
    if cmd_output(wt, "git", &["merge-base", "--is-ancestor", base, branch])
        .await
        .is_err()
    {
        return Ok(Landing::BaseMoved);
    }

    // 3. Merge into the base where it is checked out, else fast-forward its ref.
    let porcelain = cmd_output(wt, "git", &["worktree", "list", "--porcelain"])
        .await
        .map_err(err)?;
    match checkout_of(&porcelain, base) {
        Some(dir) => {
            if cmd_output(&dir, "git", &["diff", "--cached", "--quiet"])
                .await
                .is_err()
            {
                return Err(format!(
                    "{base} is checked out in {} with staged changes; commit or unstage them first",
                    dir.display()
                ));
            }
            let clean = cmd_output(&dir, "git", &["diff", "--quiet", "HEAD"])
                .await
                .is_ok();
            let m = merge_command(branch, title);
            let args: Vec<&str> = m[1..].iter().map(String::as_str).collect();
            log(format!("{} (in {})", shell_words(&m), dir.display()));
            if let Err(e) = cmd_output(&dir, "git", &args).await {
                // Can't conflict (the branch contains the base), but never abort over
                // the user's own uncommitted changes.
                let started =
                    cmd_output(&dir, "git", &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
                        .await
                        .is_ok();
                if clean && started {
                    let _ = cmd_output(&dir, "git", &["merge", "--abort"]).await;
                }
                return Err(err(e));
            }
        }
        None => {
            let sha = |r: String| async move {
                cmd_output(wt, "git", &["rev-parse", &r])
                    .await
                    .map(|s| s.trim().to_string())
                    .map_err(err)
            };
            let new = sha(format!("refs/heads/{branch}")).await?;
            let old = sha(format!("refs/heads/{base}")).await?;
            let c = fast_forward_command(base, &new, &old);
            let args: Vec<&str> = c[1..].iter().map(String::as_str).collect();
            log(shell_words(&c));
            cmd_output(wt, "git", &args).await.map_err(err)?;
        }
    }
    Ok(Landing::Landed(
        cmd_output(
            wt,
            "git",
            &["rev-parse", "--short", &format!("refs/heads/{base}")],
        )
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_prompt() {
        assert!(is_trust_prompt(
            "Quick safety check ❯ No, exit\n  Yes, I trust this folder"
        ));
        assert!(is_trust_prompt("❯No,exitYes,Itrustthisfolder"));
        assert!(!is_trust_prompt("Do you want to proceed? 1. Yes"));
    }

    #[test]
    fn fingerprint() {
        let f = |d: &str, u: &[(&str, &str)]| {
            let u: Vec<(String, Vec<u8>)> = u
                .iter()
                .map(|(n, c)| (n.to_string(), c.as_bytes().to_vec()))
                .collect();
            diff_fingerprint(d.as_bytes(), &u)
        };
        let base = f("d", &[("a", "x")]);
        assert_eq!(base, f("d", &[("a", "x")]));
        assert_ne!(base, f("e", &[("a", "x")]));
        assert_ne!(base, f("d", &[("b", "x")]));
        assert_ne!(base, f("d", &[("a", "y")]));
        assert_ne!(f("", &[("ab", "c")]), f("", &[("a", "bc")]));
        assert_eq!(base.len(), 16);
    }

    #[test]
    fn numstat() {
        let m = parse_numstat("3\t1\tsrc/a.rs\n-\t-\timg.png\n10\t0\tb c.txt\n");
        assert_eq!(m["src/a.rs"], (3, 1));
        assert_eq!(m["img.png"], (0, 0));
        assert_eq!(m["b c.txt"], (10, 0));
    }

    #[test]
    fn pr_cmds() {
        let c = pr_commands("mimir/x", "main", "T", "B", true, false);
        assert_eq!(c[2], ["git", "push", "-u", "origin", "mimir/x"]);
        assert_eq!(c[3].last().unwrap(), "--draft");
        assert!(
            !pr_commands("b", "main", "T", "B", false, false)[3].contains(&"--draft".to_string())
        );
        // Landing again after a follow-up pushes to the existing PR's branch.
        let again = pr_commands("mimir/x", "main", "T", "B", false, true);
        assert_eq!(again.len(), 3);
        assert!(again.iter().all(|c| c[0] == "git"));
        assert_eq!(again[2], ["git", "push", "-u", "origin", "mimir/x"]);
        assert_eq!(
            shell_words(&["a b".into(), "it's".into(), "x".into()]),
            "'a b' 'it'\\''s' x"
        );
    }

    #[test]
    fn merge_cmds() {
        let c = merge_commit_commands("T", "B");
        assert_eq!(c[0], ["git", "add", "-A"]);
        assert_eq!(c[1], ["git", "commit", "-m", "T", "-m", "B"]);
        assert_eq!(
            merge_commit_commands("T", "  ")[1],
            ["git", "commit", "-m", "T"]
        );
        assert_eq!(
            merge_command("mimir/x", "T"),
            ["git", "merge", "--no-ff", "-m", "T", "mimir/x"]
        );
        assert_eq!(
            fast_forward_command("main", "n", "o"),
            ["git", "update-ref", "refs/heads/main", "n", "o"]
        );
    }

    #[test]
    fn porcelain_checkout() {
        let p = "worktree /repo\nHEAD aaa\nbranch refs/heads/main\n\n\
                 worktree /wt/x\nHEAD bbb\nbranch refs/heads/mimir/x\n\n\
                 worktree /wt/d\nHEAD ccc\ndetached\n\n\
                 worktree /wt/main-feature\nHEAD ddd\nbranch refs/heads/main-feature\n";
        assert_eq!(checkout_of(p, "main"), Some(PathBuf::from("/repo")));
        assert_eq!(checkout_of(p, "mimir/x"), Some(PathBuf::from("/wt/x")));
        assert_eq!(checkout_of(p, "master"), None);
        assert_eq!(
            checkout_of(p, "main-feature"),
            Some(PathBuf::from("/wt/main-feature"))
        );
        assert_eq!(checkout_of("worktree /bare\nbare\n", "main"), None);
    }

    /// A temp repo on `main` (one commit with `f.txt`) plus a worktree on `mimir/x`
    /// at `<root>/wt`. Returns (root, repo, wt).
    fn merge_fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("mimir-merge-{name}-{}", new_id()));
        let (repo, wt) = (root.join("repo"), root.join("wt"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            git(&repo, &["config", k, v]);
        }
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "mimir/x",
                wt.to_str().unwrap(),
            ],
        );
        (root, repo, wt)
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    async fn land(wt: &Path) -> Result<Landing, String> {
        land_locally(wt, "mimir/x", "main", "Add g", "Body", &|_| {}).await
    }

    fn landed(l: Landing) -> String {
        match l {
            Landing::Landed(sha) => sha.unwrap(),
            Landing::BaseMoved => panic!("base moved"),
        }
    }

    #[tokio::test]
    async fn land_merges_into_clean_checkout() {
        let (root, repo, wt) = merge_fixture("clean");
        std::fs::write(wt.join("g.txt"), "new\n").unwrap();
        let sha = landed(land(&wt).await.unwrap());
        assert_eq!(sha, git(&repo, &["rev-parse", "--short", "main"]));
        // A --no-ff merge commit with two parents, titled with the subject.
        assert_eq!(
            git(&repo, &["rev-list", "--parents", "-n1", "main"])
                .split(' ')
                .count(),
            3
        );
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "main"]), "Add g");
        assert_eq!(
            git(&repo, &["log", "-1", "--format=%B", "mimir/x"]),
            "Add g\n\nBody"
        );
        assert!(repo.join("g.txt").exists());
        assert_eq!(git(&repo, &["status", "--porcelain"]), "");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn in_place_commits_on_checked_out_branch() {
        let (root, repo, _wt) = merge_fixture("inplace");
        let before = git(&repo, &["rev-parse", "HEAD"]);
        // Nothing to commit: no new commit, HEAD reported.
        let sha = commit_in_place(&repo, "Add g", "Body", false, &|_| {})
            .await
            .unwrap()
            .unwrap();
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), before);
        assert_eq!(sha, git(&repo, &["rev-parse", "--short", "HEAD"]));
        std::fs::write(repo.join("g.txt"), "new\n").unwrap();
        let sha = commit_in_place(&repo, "Add g", "Body", false, &|_| {})
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sha, git(&repo, &["rev-parse", "--short", "main"]));
        assert_eq!(
            git(&repo, &["log", "-1", "--format=%B", "main"]),
            "Add g\n\nBody"
        );
        assert_eq!(
            git(&repo, &["rev-list", "--parents", "-n1", "main"])
                .split(' ')
                .count(),
            2
        );
        assert_eq!(git(&repo, &["status", "--porcelain"]), "");
        // Dry run: logs, commits nothing.
        std::fs::write(repo.join("h.txt"), "x\n").unwrap();
        assert_eq!(
            commit_in_place(&repo, "Add h", "", true, &|_| {})
                .await
                .unwrap(),
            None
        );
        assert_eq!(git(&repo, &["rev-parse", "--short", "main"]), sha);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn land_keeps_unrelated_local_changes() {
        let (root, repo, wt) = merge_fixture("dirty");
        std::fs::write(wt.join("g.txt"), "new\n").unwrap();
        std::fs::write(repo.join("f.txt"), "local edit\n").unwrap();
        landed(land(&wt).await.unwrap());
        assert!(repo.join("g.txt").exists());
        assert_eq!(
            std::fs::read_to_string(repo.join("f.txt")).unwrap(),
            "local edit\n"
        );
        assert_eq!(git(&repo, &["status", "--porcelain"]), "M f.txt");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn land_refuses_overlapping_local_changes() {
        let (root, repo, wt) = merge_fixture("overlap");
        std::fs::write(wt.join("f.txt"), "branch edit\n").unwrap();
        std::fs::write(repo.join("f.txt"), "local edit\n").unwrap();
        let before = git(&repo, &["rev-parse", "main"]);
        let e = land(&wt).await.unwrap_err();
        assert!(e.contains("overwritten"), "{e}");
        assert_eq!(git(&repo, &["rev-parse", "main"]), before);
        assert_eq!(
            std::fs::read_to_string(repo.join("f.txt")).unwrap(),
            "local edit\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn land_refuses_staged_changes() {
        let (root, repo, wt) = merge_fixture("staged");
        std::fs::write(wt.join("g.txt"), "new\n").unwrap();
        std::fs::write(repo.join("h.txt"), "staged\n").unwrap();
        git(&repo, &["add", "h.txt"]);
        let before = git(&repo, &["rev-parse", "main"]);
        let e = land(&wt).await.unwrap_err();
        assert!(e.contains("staged changes"), "{e}");
        assert_eq!(git(&repo, &["rev-parse", "main"]), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn land_fast_forwards_unchecked_out_base() {
        let (root, repo, wt) = merge_fixture("ff");
        git(&repo, &["checkout", "-q", "--detach"]);
        std::fs::write(wt.join("g.txt"), "new\n").unwrap();
        let sha = landed(land(&wt).await.unwrap());
        assert_eq!(
            git(&repo, &["rev-parse", "main"]),
            git(&repo, &["rev-parse", "mimir/x"])
        );
        assert_eq!(sha, git(&repo, &["rev-parse", "--short", "mimir/x"]));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn moved_base_is_handed_back_then_lands() {
        let (root, repo, wt) = merge_fixture("moved");
        std::fs::write(repo.join("f.txt"), "base side\n").unwrap();
        git(&repo, &["commit", "-q", "-am", "base edit"]);
        std::fs::write(wt.join("f.txt"), "branch side\n").unwrap();
        let before = git(&repo, &["rev-parse", "main"]);
        assert_eq!(land(&wt).await.unwrap(), Landing::BaseMoved);
        // Nothing touched the base; the run's work is committed on the branch.
        assert_eq!(git(&repo, &["rev-parse", "main"]), before);
        assert_eq!(git(&repo, &["status", "--porcelain"]), "");
        assert_eq!(git(&wt, &["status", "--porcelain"]), "");

        // What the orchestrator does: merge main in and resolve the conflict.
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["merge", "main"])
            .output()
            .unwrap();
        assert!(!o.status.success());
        std::fs::write(wt.join("f.txt"), "base side\nbranch side\n").unwrap();
        git(&wt, &["add", "f.txt"]);
        git(&wt, &["commit", "-q", "--no-edit"]);

        landed(land(&wt).await.unwrap());
        assert_eq!(
            std::fs::read_to_string(repo.join("f.txt")).unwrap(),
            "base side\nbranch side\n"
        );
        assert_eq!(git(&repo, &["log", "-1", "--format=%s", "main"]), "Add g");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pane_models() {
        let mut r = Run::new("abcd1234".into(), "p".into(), "x".into());
        r.orchestrator_pane = Some("po".into());
        r.reviewer_pane = Some("pr".into());
        for (i, m) in [Some("haiku"), None].into_iter().enumerate() {
            r.workers.push(mimir_core::factory::Worker {
                id: format!("w{i}"),
                name: format!("worker-{i}"),
                pane_id: format!("pw{i}"),
                task_ids: vec![],
                status: WorkerStatus::Working,
                progress: 0,
                note: String::new(),
                files_touched: vec![],
                diff: (0, 0),
                model: m.map(str::to_string),
                effort: None,
                doing: String::new(),
                doing_at: 0,
                started_at: 0,
                finished_at: None,
                last_file: String::new(),
            });
        }
        let mut cfg = Config::default();
        assert_eq!(model(&cfg, &r, "po"), None);
        assert_eq!(model(&cfg, &r, "pw1"), None);
        cfg.factory.orchestrator_model = Some("opus".into());
        cfg.factory.reviewer_model = Some("sonnet".into());
        cfg.factory.worker_model = Some("sonnet".into());
        assert_eq!(model(&cfg, &r, "po").as_deref(), Some("opus"));
        assert_eq!(model(&cfg, &r, "pr").as_deref(), Some("sonnet"));
        // The orchestrator's pick wins over the configured worker model.
        assert_eq!(model(&cfg, &r, "pw0").as_deref(), Some("haiku"));
        assert_eq!(model(&cfg, &r, "pw1").as_deref(), Some("sonnet"));
        assert_eq!(model(&cfg, &r, "nope"), None);
    }

    #[test]
    fn role_efforts() {
        let mut r = Run::new("abcd1234".into(), "p".into(), "x".into());
        r.orchestrator_pane = Some("po".into());
        r.reviewer_pane = Some("pr".into());
        for (i, e) in [Some("low"), None].into_iter().enumerate() {
            r.workers.push(mimir_core::factory::Worker {
                id: format!("w{i}"),
                name: format!("worker-{i}"),
                pane_id: format!("pw{i}"),
                task_ids: vec![],
                status: WorkerStatus::Working,
                progress: 0,
                note: String::new(),
                files_touched: vec![],
                diff: (0, 0),
                model: None,
                effort: e.map(str::to_string),
                doing: String::new(),
                doing_at: 0,
                started_at: 0,
                finished_at: None,
                last_file: String::new(),
            });
        }
        let mut cfg = Config::default();
        assert_eq!(effort(&cfg, &r, "po"), None);
        assert_eq!(effort(&cfg, &r, "pw0").as_deref(), Some("low"));
        assert_eq!(effort(&cfg, &r, "pw1"), None);
        cfg.factory.orchestrator_effort = Some("High".into());
        cfg.factory.reviewer_effort = Some("bogus".into());
        cfg.factory.worker_effort = Some("medium".into());
        assert_eq!(effort(&cfg, &r, "po").as_deref(), Some("high"));
        // An unknown configured level is ignored rather than passed to the agent.
        assert_eq!(effort(&cfg, &r, "pr"), None);
        // The orchestrator's pick wins over the configured worker effort.
        assert_eq!(effort(&cfg, &r, "pw0").as_deref(), Some("low"));
        assert_eq!(effort(&cfg, &r, "pw1").as_deref(), Some("medium"));
    }

    #[test]
    fn edits_are_recorded_relative() {
        let mut st = AppState::default();
        let mut r = Run::new("abcd1234".into(), "p".into(), "x".into());
        r.workers.push(mimir_core::factory::Worker {
            id: "w1".into(),
            name: "worker-1".into(),
            pane_id: "pw".into(),
            task_ids: vec![],
            status: WorkerStatus::Working,
            progress: 0,
            note: String::new(),
            files_touched: vec![],
            diff: (0, 0),
            model: None,
            effort: None,
            doing: String::new(),
            doing_at: 0,
            started_at: 0,
            finished_at: None,
            last_file: String::new(),
        });
        st.runs.push(r);
        let cwd = Path::new("/wt/run");
        assert!(record_edit(&mut st, "pw", cwd, "/wt/run/src/a.rs"));
        assert!(!record_edit(&mut st, "pw", cwd, "/wt/run/src/a.rs"));
        assert!(!record_edit(&mut st, "pw", cwd, "/elsewhere/b.rs"));
        assert!(!record_edit(&mut st, "other", cwd, "/wt/run/c.rs"));
        assert_eq!(st.runs[0].workers[0].files_touched, ["src/a.rs"]);

        let p = serde_json::json!({"hook_event_name":"PostToolUse","tool_name":"Edit","tool_input":{"file_path":"/wt/run/x.rs"}});
        assert_eq!(edited_file(&p).as_deref(), Some("/wt/run/x.rs"));
        let p = serde_json::json!({"tool_name":"Bash","tool_input":{"command":"ls"}});
        assert_eq!(edited_file(&p), None);

        // The latest edit becomes last_file; doing is set per pane.
        assert!(record_edit(&mut st, "pw", cwd, "/wt/run/src/b.rs"));
        assert!(record_edit(&mut st, "pw", cwd, "/wt/run/src/a.rs"));
        assert_eq!(st.runs[0].workers[0].last_file, "src/a.rs");
        assert_eq!(
            st.runs[0].workers[0].files_touched,
            ["src/a.rs", "src/b.rs"]
        );
        assert!(set_doing(&mut st, "pw", "$ ls".into(), 5));
        assert!(!set_doing(&mut st, "pw", "$ ls".into(), 5));
        assert!(!set_doing(&mut st, "other", "$ ls".into(), 5));
        assert_eq!(st.runs[0].workers[0].doing, "$ ls");
        assert_eq!(st.runs[0].workers[0].doing_at, 5);

        st.runs[0].reviewer_pane = Some("pr".into());
        st.runs[0].stage = Stage::Review;
        st.runs[0].reviewer_activity.start_round(1, 1);
        assert!(
            !set_doing(&mut st, "pr", "old turn".into(), 4),
            "not armed yet"
        );
        assert!(arm_reviewer(&mut st, "pr"));
        assert!(!arm_reviewer(&mut st, "pr"));
        assert!(set_doing(&mut st, "pr", "reading src/a.rs".into(), 5));
        assert!(!set_doing(&mut st, "pr", "reading src/a.rs".into(), 5));
        assert_eq!(st.runs[0].reviewer_activity.doing, "reading src/a.rs");
        assert_eq!(st.runs[0].reviewer_activity.steps, 1);
        st.runs[0].stage = Stage::Gate;
        assert!(!set_doing(&mut st, "pr", "$ ls".into(), 6));
    }

    #[test]
    fn describes_tool_calls() {
        use serde_json::json;
        let cwd = Path::new("/wt/run");
        let claude = |tool: &str, input: serde_json::Value| {
            describe_tool(
                &json!({"hook_event_name":"PreToolUse","tool_name":tool,"tool_input":input}),
                cwd,
            )
        };
        let d = |tool: &str, input: serde_json::Value| claude(tool, input).unwrap();
        assert_eq!(
            d(
                "Bash",
                json!({"command":"cd /wt/run && pnpm test --filter web\necho hi"})
            ),
            "$ pnpm test --filter web"
        );
        assert_eq!(
            d("Bash", json!({"command":"cd a && cd b && cargo  test"})),
            "$ cargo test"
        );
        assert_eq!(
            claude("Bash", json!({"command":"mimir report progress 40 \"x\""})),
            None
        );
        assert_eq!(
            claude(
                "Bash",
                json!({"command":"mimir report done --json - <<'EOF'\n{}\nEOF"})
            ),
            None
        );
        assert_eq!(
            d("Edit", json!({"file_path":"/wt/run/apps/web/board.tsx"})),
            "✎ apps/web/board.tsx"
        );
        assert_eq!(
            d("Write", json!({"file_path":"src/new.rs"})),
            "✎ src/new.rs"
        );
        assert_eq!(
            d("Read", json!({"file_path":"/wt/run/src/a.rs"})),
            "reading src/a.rs"
        );
        assert_eq!(
            d("Read", json!({"file_path":"/etc/hosts"})),
            "reading /etc/hosts"
        );
        assert_eq!(
            d("Grep", json!({"pattern":"maxRetries"})),
            "searching 'maxRetries'"
        );
        assert_eq!(
            d("Glob", json!({"pattern":"**/*.rs"})),
            "searching '**/*.rs'"
        );
        assert_eq!(
            d(
                "Agent",
                json!({"description":"write migrations","prompt":"…"})
            ),
            "subagent: write migrations"
        );
        assert_eq!(
            d("WebSearch", json!({"query":"ratatui gauge"})),
            "web: ratatui gauge"
        );
        assert_eq!(
            d("WebFetch", json!({"url":"https://docs.rs"})),
            "web: https://docs.rs"
        );
        assert_eq!(d("TodoWrite", json!({"todos":[]})), "TodoWrite");
        let long = d("Bash", json!({"command":"x".repeat(300)}));
        assert_eq!(long.chars().count(), 120);
        assert!(long.ends_with('…'));
        assert_eq!(describe_tool(&json!({"hook_event_name":"Stop"}), cwd), None);

        // agy payloads.
        let agy = |name: &str, args: serde_json::Value| {
            describe_tool(
                &json!({"hookEventName":"PostToolUse","toolCall":{"name":name,"args":args}}),
                cwd,
            )
            .unwrap()
        };
        assert_eq!(
            agy("run_command", json!({"CommandLine":"npm test"})),
            "$ npm test"
        );
        assert_eq!(
            agy("write_to_file", json!({"TargetFile":"/wt/run/a.rs"})),
            "✎ a.rs"
        );
        assert_eq!(
            agy("view_file", json!({"AbsolutePath":"/wt/run/src/lib.rs"})),
            "reading src/lib.rs"
        );
        assert_eq!(
            agy("grep_search", json!({"Query":"fn main"})),
            "searching 'fn main'"
        );
        assert_eq!(agy("browser_click", json!({})), "browser_click");
    }

    #[test]
    fn attributes_changed_files_to_workers() {
        use mimir_core::factory::{Task, TaskStatus, Worker};
        let mut r = Run::new("abcd1234".into(), "p".into(), "x".into());
        for (i, touched) in [vec!["shared.rs"], vec![]].into_iter().enumerate() {
            r.workers.push(Worker {
                id: format!("w{}", i + 1),
                name: format!("worker-{}", i + 1),
                pane_id: format!("pw{i}"),
                task_ids: vec![],
                status: WorkerStatus::Working,
                progress: 0,
                note: String::new(),
                files_touched: touched.into_iter().map(str::to_string).collect(),
                diff: (0, 0),
                model: None,
                effort: None,
                doing: String::new(),
                doing_at: 0,
                started_at: 0,
                finished_at: None,
                last_file: String::new(),
            });
        }
        let task = |id: &str, w: &str, files: &[&str]| Task {
            id: id.into(),
            title: id.into(),
            detail: String::new(),
            files: files.iter().map(|f| f.to_string()).collect(),
            worker: Some(w.into()),
            status: TaskStatus::Pending,
        };
        r.tasks = vec![
            task("t1", "w1", &["apps/web/", "db/schema.sql"]),
            task(
                "t2",
                "w2",
                &["apps/web/src/app/tasks/", "apps/api/**", "README.md"],
            ),
            task("t3", "w1", &["apps/api/src"]),
        ];
        let changed: Vec<String> = [
            "shared.rs",                       // already touched by w1
            "apps/web/src/board.tsx",          // w1 (apps/web/)
            "apps/web/src/app/tasks/page.tsx", // w2: longer entry wins
            "apps/api/src/x.ts",               // w1: apps/api/src is longer than apps/api/
            "apps/api/y.ts",                   // w2 (glob)
            "README.md",                       // w2 exact
            "db/schema.sql",                   // w1 exact
            "db/schema.sql.bak",               // not under db/schema.sql
            "apps/webby/z.ts",                 // not under apps/web/
            "Cargo.lock",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let a = attribute(&r, &changed);
        assert_eq!(
            a.new_files,
            vec![
                vec![
                    "apps/web/src/board.tsx",
                    "apps/api/src/x.ts",
                    "db/schema.sql"
                ],
                vec![
                    "apps/web/src/app/tasks/page.tsx",
                    "apps/api/y.ts",
                    "README.md"
                ],
            ]
        );
        assert_eq!(
            a.unattributed,
            ["db/schema.sql.bak", "apps/webby/z.ts", "Cargo.lock"]
        );
        // Ties go to the first worker.
        r.tasks.push(task("t4", "w2", &["db/schema.sql"]));
        let a = attribute(&r, &["db/schema.sql".to_string()]);
        assert_eq!(a.new_files, vec![vec!["db/schema.sql"], vec![]]);
    }

    #[test]
    fn dormant_panes() {
        let mut st = AppState::default();
        let mut r = Run::new("abcd1234".into(), "p".into(), "x".into());
        r.orchestrator_pane = Some("po".into());
        r.reviewer_pane = Some("pr".into());
        r.stage = Stage::Gate;
        st.runs.push(r);
        assert!(!pane_dormant(&st, "po"));
        assert!(pane_dormant(&st, "pr"));
        assert!(!pane_dormant(&st, "unrelated"));
        // A landed run keeps its orchestrator up for follow-ups until archived.
        st.runs[0].stage = Stage::Done;
        assert!(!pane_dormant(&st, "po"));
        assert!(pane_dormant(&st, "pr"));
        st.runs[0].archived = true;
        assert!(pane_dormant(&st, "po"));
        st.runs[0].archived = false;
        st.runs[0].stage = Stage::Failed;
        assert!(pane_dormant(&st, "po"));
    }

    #[test]
    fn prune_retired_worker_panes() {
        let pane = |id: &str, title: &str, kind: PaneKind| Pane {
            id: id.into(),
            kind,
            cwd: PathBuf::from("/tmp"),
            title: title.into(),
            status: Status::Idle,
            last_output: 0,
            context_tokens: None,
            tokens: Default::default(),
            command: None,
        };
        let agent = || PaneKind::Agent {
            agent: "claude".into(),
            agent_session_id: Some("a".into()),
        };
        let mut st = AppState::default();
        let mut r = Run::new("abcd1234".into(), "p".into(), "x".into());
        r.orchestrator_pane = Some("po".into());
        r.reviewer_pane = Some("pr".into());
        let mut w: mimir_core::factory::Worker =
            serde_json::from_str(r#"{"id":"w1","name":"worker-1","pane_id":"w1"}"#).unwrap();
        w.status = WorkerStatus::Stopped;
        r.workers.push(w);
        st.runs.push(r);
        let mk = |id: &str, archived: bool, panes: Vec<Pane>| Session {
            id: id.into(),
            project_id: "p".into(),
            title: "x".into(),
            worktree: None,
            panes,
            created_at: 0,
            archived,
            run_id: Some("abcd1234".into()),
            hub: None,
        };
        let panes = || {
            vec![
                pane("po", "orchestrator", agent()),
                pane("pr", "reviewer", agent()),
                pane("w1", "worker-1", agent()),
                pane("old", "worker-1", agent()),
                pane("sh", "worker-1", PaneKind::Shell),
                pane("other", "notes", agent()),
            ]
        };
        st.sessions.push(mk("s", false, panes()));
        st.sessions.push(mk("arch", true, panes()));
        assert_eq!(prune_retired_panes(&mut st), ["old"]);
        let ids: Vec<&str> = st.sessions[0].panes.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["po", "pr", "w1", "sh", "other"]);
        assert_eq!(st.sessions[1].panes.len(), 6);
    }

    #[test]
    fn interrupted_run_panes() {
        let pane = |id: &str, status: Status, sid: Option<&str>| Pane {
            id: id.into(),
            kind: PaneKind::Agent {
                agent: "claude".into(),
                agent_session_id: sid.map(Into::into),
            },
            cwd: PathBuf::from("/tmp"),
            title: id.into(),
            status,
            last_output: 0,
            context_tokens: None,
            tokens: Default::default(),
            command: None,
        };
        let mut st = AppState::default();
        let mut r = Run::new("abcd1234".into(), "p".into(), "x".into());
        r.orchestrator_pane = Some("po".into());
        r.reviewer_pane = Some("pr".into());
        r.stage = Stage::Review;
        st.runs.push(r);
        st.sessions.push(Session {
            id: "s".into(),
            project_id: "p".into(),
            title: "x".into(),
            worktree: None,
            panes: vec![
                pane("po", Status::Idle, Some("a")),
                pane("pr", Status::Working, Some("b")),
                pane("plain", Status::Working, Some("c")),
            ],
            created_at: 0,
            archived: false,
            run_id: Some("abcd1234".into()),
            hub: None,
        });
        // Only the busy run pane; "plain" isn't part of the run.
        assert_eq!(interrupted_panes(&st), ["pr"]);
        // No session id: it starts fresh, nothing to continue.
        st.sessions[0].panes[1] = pane("pr", Status::Waiting, None);
        assert!(interrupted_panes(&st).is_empty());
        st.sessions[0].panes[1] = pane("pr", Status::Waiting, Some("b"));
        assert_eq!(interrupted_panes(&st), ["pr"]);
        // Paused runs stay put.
        st.runs[0].paused = true;
        assert!(interrupted_panes(&st).is_empty());
    }
}
