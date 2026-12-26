//! The build factory: a request goes in, an orchestrator plans it, workers build it in a
//! worktree, a reviewer loops findings back to the workers (at most `max_review_rounds`),
//! and a PR is created behind a manual gate.
//!
//! This module holds the shared data model (persisted in `state.json`, broadcast to every
//! client) and the payloads agents send with `mimir report`. The pure transition logic
//! lives in `factory::engine`; the daemon executes its effects.

pub mod engine;
pub mod prompts;
pub mod syna;

use crate::model::{Id, now_secs};
use serde::{Deserialize, Serialize};

/// Pipeline stage of a run. The five visible stages are Intake..=Gate.
#[derive(
    Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default, Hash, PartialOrd, Ord,
)]
pub enum Stage {
    /// Waiting for a free worker slot.
    #[default]
    Queued,
    Intake,
    Plan,
    Build,
    Review,
    Gate,
    /// PR created.
    Done,
    /// Aborted, or a step failed in a way that needs a new run.
    Failed,
    /// Rejected at intake or discarded at the gate.
    Discarded,
}

impl Stage {
    /// The five stages shown in pipeline bars and dot tracks.
    pub const PIPELINE: [Stage; 5] = [
        Stage::Intake,
        Stage::Plan,
        Stage::Build,
        Stage::Review,
        Stage::Gate,
    ];
    /// Kanban columns.
    pub const BOARD: [Stage; 6] = [
        Stage::Queued,
        Stage::Intake,
        Stage::Plan,
        Stage::Build,
        Stage::Review,
        Stage::Gate,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Stage::Queued => "Queued",
            Stage::Intake => "Intake",
            Stage::Plan => "Plan",
            Stage::Build => "Build",
            Stage::Review => "Review",
            Stage::Gate => "Create PR",
            Stage::Done => "Done",
            Stage::Failed => "Failed",
            Stage::Discarded => "Discarded",
        }
    }
    /// Index in `PIPELINE` (Queued = None; finished stages = past the end).
    pub fn pipeline_index(self) -> Option<usize> {
        match self {
            Stage::Queued => None,
            Stage::Intake => Some(0),
            Stage::Plan => Some(1),
            Stage::Build => Some(2),
            Stage::Review => Some(3),
            Stage::Gate => Some(4),
            Stage::Done | Stage::Failed | Stage::Discarded => Some(5),
        }
    }
    /// Landed (Done) or ended (Failed/Discarded).
    pub fn is_finished(self) -> bool {
        matches!(self, Stage::Done | Stage::Failed | Stage::Discarded)
    }
    /// Ended for good (Failed/Discarded); a Done run stays open until archived.
    pub fn is_closed(self) -> bool {
        matches!(self, Stage::Failed | Stage::Discarded)
    }
}

/// Why a run is waiting on the user.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Blocker {
    /// The orchestrator asked questions at intake.
    Questions,
    /// Still blocking after the last review round (or a step failed); user decides.
    Escalation,
    /// Ready to create the PR; waits for approve / send back / draft / discard.
    Gate,
    /// A review round's findings wait for the user to choose which to act on
    /// (`Run::approve_findings`).
    Findings,
}

/// Where a request came from.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
pub enum Source {
    #[default]
    Text,
    /// A Linear issue key like "LIN-123" (the orchestrator fetches it via its Linear MCP).
    Linear { key: String },
}

impl Source {
    /// Detect a Linear issue key or URL in a request ("LIN-123", "https://linear.app/x/issue/ABC-12/...").
    pub fn detect(request: &str) -> Source {
        let r = request.trim();
        let key_like = |s: &str| {
            let mut parts = s.splitn(2, '-');
            let (Some(team), Some(num)) = (parts.next(), parts.next()) else {
                return false;
            };
            !team.is_empty()
                && team.len() <= 10
                && team
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && team.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && !num.is_empty()
                && num.chars().all(|c| c.is_ascii_digit())
        };
        if !r.contains(char::is_whitespace) {
            if key_like(r) {
                return Source::Linear { key: r.to_string() };
            }
            if r.contains("linear.app/")
                && let Some(i) = r.find("/issue/")
            {
                let key = r[i + 7..]
                    .split('/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                if key_like(&key) {
                    return Source::Linear { key };
                }
            }
        }
        Source::Text
    }
}

/// Which agent role a pane plays in a run.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Role {
    Orchestrator,
    Worker,
    Reviewer,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::Orchestrator => "orchestrator",
            Role::Worker => "worker",
            Role::Reviewer => "reviewer",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Question {
    pub id: Id,
    pub text: String,
    /// Suggested answers (picked with a/b/c…); free text is always allowed.
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub answer: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TaskStatus {
    #[default]
    Pending,
    InProgress,
    Done,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Task {
    pub id: Id,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    /// Files the orchestrator expects this task to touch.
    #[serde(default)]
    pub files: Vec<String>,
    /// Worker (`Worker::id`) assigned to this task.
    #[serde(default)]
    pub worker: Option<Id>,
    #[serde(default)]
    pub status: TaskStatus,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum WorkerStatus {
    /// Spawned, not yet reported anything.
    #[default]
    Starting,
    Working,
    /// Went idle without reporting `done`: probably needs the user.
    Stalled,
    /// Fixing review findings.
    Rework,
    Done,
    /// Pane killed (gate, abort); can be resumed.
    Stopped,
}

/// Most recent steps kept in `ReviewerActivity::recent`.
pub const REVIEWER_TRAIL: usize = 5;

/// What the reviewer is doing in the current review round: tool calls of the built-in
/// reviewer pane, or syna's progress lines.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ReviewerActivity {
    /// Review round this belongs to (0 = no round yet).
    #[serde(default)]
    pub round: u8,
    /// Unix secs when the round started.
    #[serde(default)]
    pub started_at: u64,
    /// Unix secs when the round's verdict (findings/approve) arrived or the review ended.
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// Current/last step, same style as `Worker::doing`.
    #[serde(default)]
    pub doing: String,
    #[serde(default)]
    pub doing_at: u64,
    /// Last `REVIEWER_TRAIL` distinct steps, oldest first; the last one equals `doing`.
    #[serde(default)]
    pub recent: Vec<String>,
    /// Steps recorded this round.
    #[serde(default)]
    pub steps: u32,
    /// The built-in reviewer pane has started this round's prompt (its `UserPromptSubmit`),
    /// so its tool calls belong to this round and not to a turn left over from the last.
    /// Only Claude sends that hook: for agy, which has no prompt-start signal, the built-in
    /// reviewer's steps are not recorded (the panel shows "starting up…"). If a Claude
    /// pane folds the prompt into a running turn without the hook, the same happens.
    #[serde(default)]
    pub armed: bool,
    /// A verdict (findings or approve) arrived for this round; false when the round ended
    /// some other way (e.g. sent to the gate after a failed review).
    #[serde(default)]
    pub verdict: bool,
}

impl ReviewerActivity {
    /// Reset for a new round.
    pub fn start_round(&mut self, round: u8, now: u64) {
        *self = ReviewerActivity {
            round,
            started_at: now,
            ..Default::default()
        };
    }

    /// Record a step. Returns false (no change) when nothing changed or the round is
    /// finished or not started.
    pub fn record(&mut self, doing: String, now: u64) -> bool {
        if self.round == 0 || self.finished_at.is_some() {
            return false;
        }
        if doing == self.doing && now == self.doing_at {
            return false;
        }
        if self.recent.last() != Some(&doing) {
            self.recent.push(doing.clone());
            if self.recent.len() > REVIEWER_TRAIL {
                let extra = self.recent.len() - REVIEWER_TRAIL;
                self.recent.drain(..extra);
            }
        }
        self.doing = doing;
        self.doing_at = now;
        self.steps += 1;
        true
    }

    /// Mark the round finished (idempotent).
    pub fn finish(&mut self, now: u64) {
        if self.round != 0 && self.finished_at.is_none() {
            self.finished_at = Some(now);
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Worker {
    /// Stable id within the run (also used as `Finding::worker`).
    pub id: Id,
    /// Display name, "worker-1"…
    pub name: String,
    /// The PTY pane this worker runs in (in the run's session).
    pub pane_id: Id,
    #[serde(default)]
    pub task_ids: Vec<Id>,
    #[serde(default)]
    pub status: WorkerStatus,
    /// 0..=100, as reported with `mimir report progress`.
    #[serde(default)]
    pub progress: u8,
    /// Last progress note or done summary.
    #[serde(default)]
    pub note: String,
    /// Files this worker edited (from tool hooks), worktree-relative.
    #[serde(default)]
    pub files_touched: Vec<String>,
    /// Lines added / removed in `files_touched` vs the base branch.
    #[serde(default)]
    pub diff: (u32, u32),
    /// Model alias the orchestrator picked for this worker ("haiku", "sonnet", "opus").
    /// None: `[factory] worker_model`, else the agent's default.
    #[serde(default)]
    pub model: Option<String>,
    /// Effort level the orchestrator picked for this worker (see [`EFFORTS`]).
    /// None: `[factory] worker_effort`, else the agent's default.
    #[serde(default)]
    pub effort: Option<String>,
    /// Short live description of the worker's current/last tool call, e.g.
    /// "$ pnpm test --filter web", "✎ apps/web/src/board.tsx", "reading src/a.rs",
    /// "searching 'maxRetries'", "subagent: write migrations". Empty if none.
    #[serde(default)]
    pub doing: String,
    /// Unix secs when `doing` was last set (0 = never).
    #[serde(default)]
    pub doing_at: u64,
    /// Unix secs when the worker was spawned (0 = unknown).
    #[serde(default)]
    pub started_at: u64,
    /// Unix secs when it reported done; cleared when it goes back to Rework/Working.
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// Worktree-relative path of the most recently changed file attributed to this
    /// worker (empty if none).
    #[serde(default)]
    pub last_file: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Severity {
    Blocking,
    Nit,
}

/// Review levels, most severe first (syna's levels).
pub const FINDING_LEVELS: &[&str] = &["critical", "major", "minor", "nit"];

/// The review level of a finding: `level` if it is one of `FINDING_LEVELS`, else derived
/// from the severity (Blocking -> major, Nit -> nit).
pub fn finding_level(severity: Severity, level: Option<&str>) -> &'static str {
    if let Some(l) = level {
        let l = l.trim().to_ascii_lowercase();
        if let Some(found) = FINDING_LEVELS.iter().find(|x| **x == l) {
            return found;
        }
    }
    match severity {
        Severity::Blocking => "major",
        Severity::Nit => "nit",
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Finding {
    pub id: Id,
    pub severity: Severity,
    /// `Worker::id` this finding is routed to (None: unassigned, goes to worker-1).
    #[serde(default)]
    pub worker: Option<Id>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    pub text: String,
    /// Review round that produced it (1-based).
    pub round: u8,
    /// The user overrode it (no longer blocks).
    #[serde(default)]
    pub overridden: bool,
    /// Sent to its worker to fix.
    #[serde(default)]
    pub sent: bool,
    /// Same file/line/text as this earlier finding that was already sent to a worker:
    /// carried as unresolved, never re-sent.
    #[serde(default)]
    pub repeat_of: Option<Id>,
    /// The reviewer's own severity label (critical/major/minor/nit), if it gave one.
    #[serde(default)]
    pub level: Option<String>,
    /// Its level was not in `[factory] act_on` when recorded: kept and shown, but never
    /// sent to a worker and never blocking.
    #[serde(default)]
    pub muted: bool,
}

impl Finding {
    pub fn blocks(&self) -> bool {
        self.severity == Severity::Blocking && !self.overridden && !self.muted
    }

    /// Review level (critical/major/minor/nit).
    pub fn level(&self) -> &'static str {
        finding_level(self.severity, self.level.as_deref())
    }

    /// A repeat of a finding already sent to a worker in an earlier round.
    pub fn unresolved(&self) -> bool {
        self.repeat_of.is_some()
    }
}

/// Why a run was handed to the gate without the reviewer's approval.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReviewHalt {
    /// `max_review_rounds` rounds ran and blocking findings are still open.
    BudgetReached,
    /// The workers' fix round left the worktree diff unchanged (or the reviewer only
    /// re-raised findings already sent): another round would loop.
    Stalled,
}

impl ReviewHalt {
    pub fn label(self) -> &'static str {
        match self {
            ReviewHalt::BudgetReached => "budget reached",
            ReviewHalt::Stalled => "stalled",
        }
    }
}

/// A review round waiting for the worktree diff fingerprint (`Event::DiffHashed`).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct DiffCheck {
    /// The round reviews the whole diff (not only the changes since the last round).
    pub full: bool,
    /// Requested explicitly by the user (full review, extra round): the round runs even on
    /// an unchanged diff. Only automatic rounds (workers done) stall on one.
    #[serde(default)]
    pub forced: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CheckKind {
    Tests,
    Lint,
    ReviewerApproval,
    Assumptions,
    Migration,
}

impl CheckKind {
    pub fn label(self) -> &'static str {
        match self {
            CheckKind::Tests => "Tests",
            CheckKind::Lint => "Lint",
            CheckKind::ReviewerApproval => "Reviewer approval",
            CheckKind::Assumptions => "Assumptions to confirm",
            CheckKind::Migration => "DB migration",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CheckState {
    #[default]
    Pending,
    Running,
    Pass,
    /// Needs a look but doesn't block (assumptions, migration present).
    Warn,
    Fail,
    /// Not configured (e.g. no test command).
    Skipped,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Check {
    pub kind: CheckKind,
    #[serde(default)]
    pub state: CheckState,
    #[serde(default)]
    pub detail: String,
}

/// Where a finished run lands.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Target {
    /// Commit, push and open a pull request against the base branch.
    #[default]
    Pr,
    /// Commit and merge the run's branch into the base branch locally (no remote needed).
    LocalMerge,
}

impl Target {
    pub fn label(self) -> &'static str {
        match self {
            Target::Pr => "Open a pull request",
            Target::LocalMerge => "Merge into the base branch locally",
        }
    }
}

/// Who reviews a run's rounds.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
#[serde(rename_all = "lowercase")]
pub enum RunReviewer {
    /// mimir's own reviewer agent pane.
    #[default]
    Builtin,
    /// The syna daemon (one syna review per run, one iteration per round).
    Syna,
}

impl RunReviewer {
    pub fn label(self) -> &'static str {
        match self {
            RunReviewer::Builtin => "built-in",
            RunReviewer::Syna => "syna",
        }
    }
}

/// A run's link to its syna review (when `Run::reviewer` is `Syna`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct SynaLink {
    /// The syna review id, once submitted.
    pub review_id: Option<String>,
    /// syna iteration (1-based) reviewing `round`, once submitted
    pub iteration: Option<u32>,
    /// mimir review_round the last submit/rereview was for
    pub round: u8,
    /// last failure, shown on the run screen; cleared on retry/next round
    pub error: Option<String>,
    /// latest progress line
    pub status: String,
    /// The round is a full review (kept for a retry or the built-in fallback).
    pub full: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
pub struct PrDraft {
    pub title: String,
    pub body: String,
}

/// What kind of question an agent raised in its pane.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum AskKind {
    /// A question dialog is open in the pane (Claude's AskUserQuestion); can be answered
    /// from mimir.
    Dialog,
    /// A permission, plan-approval or elicitation prompt in the pane; answered only in
    /// the pane.
    Permission,
    /// The agent ended its turn with a message (usually a question) instead of reporting.
    Stopped,
}

/// A question an agent of the run is waiting on the user for (raised on the run screen).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct AgentQuestion {
    /// The agent's pane.
    pub pane_id: Id,
    pub kind: AskKind,
    pub text: String,
    /// Suggested answers (dialog options), if any.
    #[serde(default)]
    pub options: Vec<String>,
    /// Unix secs when it was asked.
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct LogEntry {
    pub ts: u64,
    /// "orchestrator", "worker-2", "reviewer", "you", "mimir".
    pub who: String,
    pub text: String,
}

/// Most samples kept in `Run::token_history`; past it every other one is dropped.
pub const TOKEN_HISTORY_MAX: usize = 240;
/// Samples closer together than this (secs) overwrite each other.
const TOKEN_SAMPLE_GAP: u64 = 60;

/// The run's cumulative token totals at a point in time (unix secs).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
pub struct TokenSample {
    pub at: u64,
    pub total: u64,
    pub output: u64,
}

/// Add cumulative totals at `now` to a token history (at most one sample per
/// `TOKEN_SAMPLE_GAP`, at most `TOKEN_HISTORY_MAX` samples).
pub fn sample_tokens(history: &mut Vec<TokenSample>, t: &crate::usage::TokenTotals, now: u64) {
    let sample = TokenSample {
        at: now,
        total: t.total(),
        output: t.output,
    };
    match history.last_mut() {
        // Keep the older timestamp: otherwise steady activity would never start a new sample.
        Some(last) if now.saturating_sub(last.at) < TOKEN_SAMPLE_GAP => {
            last.total = sample.total;
            last.output = sample.output;
        }
        _ => history.push(sample),
    }
    if history.len() > TOKEN_HISTORY_MAX {
        // Keep every other sample, always the last one.
        let n = history.len();
        let h = std::mem::take(history);
        *history = h
            .into_iter()
            .enumerate()
            .filter(|(i, _)| (n - 1 - i) % 2 == 0)
            .map(|(_, s)| s)
            .collect();
    }
}

/// Tokens spent per time bucket of a token history (see `Run::token_buckets`).
pub fn token_buckets(history: &[TokenSample], n: usize, now: u64) -> Vec<u64> {
    let mut out = vec![0u64; n];
    let (Some(first), Some(last)) = (history.first(), history.last()) else {
        return out;
    };
    if n == 0 {
        return out;
    }
    let start = first.at;
    let span = now.max(last.at).saturating_sub(start).max(1) as u128;
    let mut prev = first.total;
    for s in &history[1..] {
        let i = ((s.at.saturating_sub(start) as u128 * n as u128) / span) as usize;
        out[i.min(n - 1)] += s.total.saturating_sub(prev);
        prev = prev.max(s.total);
    }
    out
}

/// Token usage of one agent pane, with the agent's display name captured when it was recorded.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct AgentTokens {
    pub agent: String,
    pub totals: crate::usage::TokenTotals,
}

/// A message sent with `mimir send` waiting for the orchestrator's next turn.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct InboxMessage {
    pub from: String,
    pub text: String,
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Run {
    pub id: Id,
    pub project_id: Id,
    /// The `Session` holding this run's worktree and agent panes (set when it starts).
    #[serde(default)]
    pub session_id: Option<Id>,
    /// Short title (from the orchestrator's context report, else the request's first line).
    pub title: String,
    #[serde(default)]
    pub source: Source,
    /// The original request text (or the Linear key/URL).
    pub request: String,
    /// Where the run lands at the gate: a PR or a local merge.
    #[serde(default)]
    pub target: Target,
    /// Skip the reviewer: when the workers are done, go straight to the gate.
    #[serde(default)]
    pub skip_review: bool,
    /// Ask the user which review findings to send back to the workers before each rework
    /// round.
    #[serde(default)]
    pub approve_findings: bool,
    /// Who reviews the rounds: the built-in reviewer pane or syna.
    #[serde(default)]
    pub reviewer: RunReviewer,
    /// The run's syna review (reviewer == Syna).
    #[serde(default)]
    pub syna: SynaLink,
    /// Work directly in the project folder on its checked-out branch (`base`), without a
    /// worktree. Always lands as a local commit on that branch (`Target::LocalMerge`).
    #[serde(default)]
    pub in_place: bool,
    /// The base branch (diffs, the PR base or the local merge target); set by the daemon
    /// when the run is created.
    #[serde(default)]
    pub base: String,
    pub stage: Stage,
    #[serde(default)]
    pub blocker: Option<Blocker>,
    #[serde(default)]
    pub paused: bool,

    // Intake
    #[serde(default)]
    pub figured_out: Vec<String>,
    #[serde(default)]
    pub questions: Vec<Question>,
    /// Assumptions made instead of answers ("let it assume"); listed in the PR body.
    #[serde(default)]
    pub assumptions: Vec<String>,
    /// What must hold for the request to be met, restated by the orchestrator; findings
    /// that break one are blocking.
    #[serde(default)]
    pub invariants: Vec<String>,

    // Agents
    #[serde(default)]
    pub orchestrator_pane: Option<Id>,
    /// Messages sent with `mimir send` waiting for the orchestrator's next turn.
    #[serde(default)]
    pub inbox: Vec<InboxMessage>,
    #[serde(default)]
    pub reviewer_pane: Option<Id>,
    /// Agent panes of this run currently stopped at a prompt in their terminal (permission
    /// request, folder trust, a question). Kept in sync by the daemon; makes the run
    /// "needs you" until someone answers in the pane.
    #[serde(default)]
    pub waiting_panes: Vec<Id>,
    /// Questions agents of this run are waiting on the user for (at most one per pane).
    /// Makes the run "needs you".
    #[serde(default)]
    pub agent_questions: Vec<AgentQuestion>,
    /// Token usage of this run's agent panes by pane id, mirrored by the daemon from the
    /// panes' transcripts (kept when panes are replaced or closed).
    #[serde(default)]
    pub tokens: std::collections::BTreeMap<Id, AgentTokens>,
    /// Cumulative run token totals over time (bounded by `TOKEN_HISTORY_MAX`).
    #[serde(default)]
    pub token_history: Vec<TokenSample>,
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub workers: Vec<Worker>,
    /// (files, added, removed) of changed files in the worktree that no worker owns.
    #[serde(default)]
    pub unattributed: (u32, u32, u32),

    // Review
    /// Current review round (0 before the first review).
    #[serde(default)]
    pub review_round: u8,
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub reviewer_approved: bool,
    /// Live view of the current review round.
    #[serde(default)]
    pub reviewer_activity: ReviewerActivity,
    /// `review_round` when the current follow-up round started (0 before any follow-up);
    /// the escalation budget (`max_review_rounds`) counts from here.
    #[serde(default)]
    pub round_base: u8,
    /// Why the run was handed to the gate without approval (budget reached / stalled);
    /// cleared when a new review round, fix round or follow-up starts.
    #[serde(default)]
    pub review_halt: Option<ReviewHalt>,
    /// Why the review halted, for people ("diff unchanged since review round 2", "only
    /// findings already sent were raised in round 3", "3/3 rounds used"); empty when
    /// `review_halt` is None.
    #[serde(default)]
    pub halt_note: String,
    /// `Finding::sent` is tracked for this run's findings (false: a run saved before it
    /// was; its earlier findings are migrated on the next review verdict).
    #[serde(default)]
    pub sent_tracked: bool,
    /// Fingerprint of the worktree diff (tracked + untracked) the last review round saw.
    #[serde(default)]
    pub reviewed_diff: Option<String>,
    /// Waiting for `Event::DiffHashed` before starting a review round.
    #[serde(default)]
    pub diff_check: Option<DiffCheck>,
    /// The last rework prompt (findings or a gate send-back note) typed into each worker
    /// in Rework, by worker id: re-delivered when the user grants an extra round after a
    /// failure in Build.
    #[serde(default)]
    pub rework_prompts: std::collections::BTreeMap<Id, String>,
    /// A follow-up plan the orchestrator sent after planning, waiting for the user to
    /// confirm (starts a new worker round in the same worktree) or decline.
    #[serde(default)]
    pub pending_plan: Option<PendingPlan>,

    // Gate
    #[serde(default)]
    pub pr_draft: PrDraft,
    #[serde(default)]
    pub checks: Vec<Check>,
    #[serde(default)]
    pub pr_url: Option<String>,
    /// The base branch the run was merged into (local merge target).
    #[serde(default)]
    pub merged_into: Option<String>,
    /// Times the orchestrator was asked to merge the moved base in during this merge
    /// attempt (caps the hand-off loop).
    #[serde(default)]
    pub merge_handoffs: u8,
    /// Archived by hand (or by discard/reject): its orchestrator is stopped and its
    /// session archived.
    #[serde(default)]
    pub archived: bool,

    #[serde(default)]
    pub log: Vec<LogEntry>,
    /// When each stage was entered (unix secs), in order.
    #[serde(default)]
    pub stage_times: Vec<(Stage, u64)>,
    pub created_at: u64,
}

impl Run {
    /// Inert: archived, Failed or Discarded. Takes no reports, sends or resumes; hidden in
    /// the UI unless showing archived runs. A Done run stays open until archived.
    pub fn is_closed(&self) -> bool {
        self.archived || self.stage.is_closed()
    }

    /// The current review round is the built-in reviewer pane's (not a live syna round).
    pub fn builtin_review_round(&self) -> bool {
        self.reviewer != RunReviewer::Syna || self.syna.round == 0
    }

    /// The review round as shown to the user: counted from the current follow-up's (or
    /// budget grant's) `round_base`. Never exceeds `max_review_rounds`.
    pub fn shown_round(&self) -> u8 {
        self.review_round.saturating_sub(self.round_base)
    }

    /// The review budget (`max` rounds since `round_base`) is used up.
    pub fn budget_used(&self, max: u8) -> bool {
        self.shown_round() >= max
    }

    pub fn new(id: Id, project_id: Id, request: String) -> Run {
        let source = Source::detect(&request);
        let title = match &source {
            Source::Linear { key } => key.clone(),
            Source::Text => {
                let first = request
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("request")
                    .trim();
                first.chars().take(72).collect()
            }
        };
        let now = now_secs();
        Run {
            id,
            project_id,
            session_id: None,
            title,
            source,
            request,
            target: Target::Pr,
            skip_review: false,
            approve_findings: false,
            reviewer: RunReviewer::Builtin,
            syna: SynaLink::default(),
            in_place: false,
            base: String::new(),
            stage: Stage::Queued,
            blocker: None,
            paused: false,
            figured_out: vec![],
            questions: vec![],
            assumptions: vec![],
            invariants: vec![],
            orchestrator_pane: None,
            inbox: vec![],
            reviewer_pane: None,
            waiting_panes: vec![],
            agent_questions: vec![],
            tokens: Default::default(),
            token_history: vec![],
            tasks: vec![],
            workers: vec![],
            unattributed: (0, 0, 0),
            review_round: 0,
            findings: vec![],
            reviewer_approved: false,
            reviewer_activity: ReviewerActivity::default(),
            round_base: 0,
            review_halt: None,
            halt_note: String::new(),
            sent_tracked: true,
            reviewed_diff: None,
            diff_check: None,
            rework_prompts: Default::default(),
            pending_plan: None,
            pr_draft: PrDraft::default(),
            checks: vec![],
            merge_handoffs: 0,
            archived: false,
            pr_url: None,
            merged_into: None,
            log: vec![],
            stage_times: vec![(Stage::Queued, now)],
            created_at: now,
        }
    }

    /// Short id for display ("r-7f2a").
    pub fn short_id(&self) -> String {
        format!("r-{}", &self.id[..self.id.len().min(4)])
    }

    /// Waiting on the user (questions, escalation, gate, a follow-up plan to confirm, a
    /// stalled worker, an agent sitting at a prompt in its pane, or an agent question
    /// raised on the run screen).
    pub fn needs_you(&self) -> bool {
        !self.is_closed()
            && (self.blocker.is_some()
                || self.pending_plan.is_some()
                || !self.waiting_panes.is_empty()
                || !self.agent_questions.is_empty()
                || self
                    .workers
                    .iter()
                    .any(|w| w.status == WorkerStatus::Stalled))
    }

    /// Stuck on the user, not a routine decision: an agent sitting at a prompt in its
    /// pane, an agent question, a stalled worker, an escalation (a step failed, waiting
    /// for an override), or a run handed to the gate because its review budget was
    /// reached or it stalled (`review_halt`).
    pub fn stuck(&self) -> bool {
        !self.is_closed()
            && (self.blocker == Some(Blocker::Escalation)
                || (self.blocker == Some(Blocker::Gate) && self.review_halt.is_some())
                || !self.waiting_panes.is_empty()
                || !self.agent_questions.is_empty()
                || self
                    .workers
                    .iter()
                    .any(|w| w.status == WorkerStatus::Stalled))
    }

    /// The question the agent in this pane is waiting on, if any.
    pub fn agent_question(&self, pane_id: &str) -> Option<&AgentQuestion> {
        self.agent_questions.iter().find(|q| q.pane_id == pane_id)
    }

    /// Display name of a pane's agent ("orchestrator", "worker-2", "reviewer").
    pub fn agent_name(&self, pane_id: &str) -> String {
        match self.role_of(pane_id) {
            Some((_, Some(w))) => w.name.clone(),
            Some((role, None)) => role.label().to_string(),
            None => "agent".into(),
        }
    }

    /// Mirrors a pane's token totals onto the run and samples the run total at `now`.
    /// Returns whether anything changed.
    pub fn record_tokens(
        &mut self,
        pane_id: &str,
        totals: crate::usage::TokenTotals,
        now: u64,
    ) -> bool {
        let mut agent = self.agent_name(pane_id);
        if agent == "agent"
            && let Some(old) = self.tokens.get(pane_id)
        {
            agent = old.agent.clone();
        }
        let new = AgentTokens { agent, totals };
        if self.tokens.get(pane_id) == Some(&new) {
            return false;
        }
        self.tokens.insert(pane_id.to_string(), new);
        let t = self.token_total();
        sample_tokens(&mut self.token_history, &t, now);
        true
    }

    /// Tokens spent per time bucket: [first sample, `now`] split into `n` equal buckets;
    /// each later sample's delta over the previous one lands in its own bucket (the first
    /// sample is the baseline, so the buckets sum to last - first).
    pub fn token_buckets(&self, n: usize, now: u64) -> Vec<u64> {
        token_buckets(&self.token_history, n, now)
    }

    /// Token usage summed per agent name: orchestrator, workers (by number), reviewer, others.
    pub fn tokens_by_agent(&self) -> Vec<(String, crate::usage::TokenTotals)> {
        let mut by: std::collections::BTreeMap<String, crate::usage::TokenTotals> =
            Default::default();
        for t in self.tokens.values() {
            by.entry(t.agent.clone()).or_default().add(&t.totals);
        }
        let mut v: Vec<_> = by.into_iter().collect();
        let rank = |n: &str| -> (u8, u64) {
            match n {
                "orchestrator" => (0, 0),
                "reviewer" => (2, 0),
                _ => match n.strip_prefix("worker-").and_then(|x| x.parse().ok()) {
                    Some(k) => (1, k),
                    None => (3, 0),
                },
            }
        };
        v.sort_by(|a, b| (rank(&a.0), &a.0).cmp(&(rank(&b.0), &b.0)));
        v
    }

    /// Token usage of the whole run.
    pub fn token_total(&self) -> crate::usage::TokenTotals {
        let mut t = crate::usage::TokenTotals::default();
        for a in self.tokens.values() {
            t.add(&a.totals);
        }
        t
    }

    /// Sidebar label: "needs you" / "gate" / "budget reached" / "stalled" / "review" /
    /// "build" / "plan" / "intake" / "queued" / …
    pub fn label(&self) -> &'static str {
        if self.blocker == Some(Blocker::Gate) && self.pending_plan.is_none() {
            return match self.review_halt {
                Some(h) => h.label(),
                None => "gate",
            };
        }
        if self.needs_you() {
            return "needs you";
        }
        if self.paused {
            return "paused";
        }
        match self.stage {
            Stage::Queued => "queued",
            Stage::Intake => "intake",
            Stage::Plan => "plan",
            Stage::Build => "build",
            Stage::Review => "review",
            Stage::Gate => "gate",
            Stage::Done => "done",
            Stage::Failed => "failed",
            Stage::Discarded => "discarded",
        }
    }

    /// Seconds since the run was created (until it finished, if it did).
    pub fn elapsed(&self, now: u64) -> u64 {
        let end = if self.stage.is_finished() {
            self.stage_times.last().map(|(_, t)| *t).unwrap_or(now)
        } else {
            now
        };
        end.saturating_sub(self.created_at)
    }

    /// When the current stage was entered.
    pub fn stage_since(&self) -> u64 {
        self.stage_times
            .last()
            .map(|(_, t)| *t)
            .unwrap_or(self.created_at)
    }

    /// Set the stage and record when it was entered (no-op if unchanged).
    pub fn set_stage(&mut self, stage: Stage, now: u64) {
        if stage != Stage::Review {
            // A review round waiting on the diff fingerprint is moot once the run moves on.
            self.diff_check = None;
        }
        if self.stage != stage {
            self.stage = stage;
            self.stage_times.push((stage, now));
        }
    }

    pub fn log(&mut self, who: impl Into<String>, text: impl Into<String>, now: u64) {
        self.log.push(LogEntry {
            ts: now,
            who: who.into(),
            text: text.into(),
        });
    }

    /// Which role (and worker, for workers) a pane plays in this run.
    pub fn role_of(&self, pane_id: &str) -> Option<(Role, Option<&Worker>)> {
        if self.orchestrator_pane.as_deref() == Some(pane_id) {
            return Some((Role::Orchestrator, None));
        }
        if self.reviewer_pane.as_deref() == Some(pane_id) {
            return Some((Role::Reviewer, None));
        }
        self.workers
            .iter()
            .find(|w| w.pane_id == pane_id)
            .map(|w| (Role::Worker, Some(w)))
    }

    pub fn worker(&self, id: &str) -> Option<&Worker> {
        self.workers.iter().find(|w| w.id == id)
    }
    pub fn worker_mut(&mut self, id: &str) -> Option<&mut Worker> {
        self.workers.iter_mut().find(|w| w.id == id)
    }

    /// Worker panes that currently hold a slot (running, not stopped/done-and-gated).
    pub fn active_workers(&self) -> usize {
        if self.stage.is_finished() || self.stage == Stage::Gate {
            return 0;
        }
        self.workers
            .iter()
            .filter(|w| w.status != WorkerStatus::Stopped)
            .count()
    }

    /// Findings of the current round that still block.
    pub fn blocking_findings(&self) -> impl Iterator<Item = &Finding> {
        let round = self.review_round;
        self.findings
            .iter()
            .filter(move |f| f.round == round && f.blocks())
    }

    /// Blocking findings still open: the current round's, each repeat replaced by the
    /// finding it repeats (the one sent to a worker), each listed once. Findings of earlier
    /// rounds the reviewer no longer raises are not open.
    pub fn open_findings(&self) -> Vec<&Finding> {
        let mut out: Vec<&Finding> = vec![];
        for f in self.blocking_findings() {
            let mut root = f;
            let mut hops = 0;
            while let Some(id) = &root.repeat_of {
                match self.findings.iter().find(|g| &g.id == id) {
                    Some(g) if hops < 16 => {
                        root = g;
                        hops += 1;
                    }
                    _ => break,
                }
            }
            if !out.iter().any(|g| g.id == root.id) {
                out.push(root);
            }
        }
        out
    }

    /// Whether "one more build/review round" makes sense for the current escalation: not
    /// when this round's review finished (a verdict arrived) and nothing blocks, unless a
    /// requested review round is still waiting on the diff hash (`diff_check`).
    pub fn offers_extra_round(&self) -> bool {
        self.diff_check.is_some()
            || !(self.stage == Stage::Review
                && self.reviewer_activity.verdict
                && self.blocking_findings().next().is_none())
    }

    /// The current round's findings the next rework would send to the workers (any
    /// severity, in order): not overridden, not sent, not an unresolved repeat. With
    /// `approve_findings` the user picks from these (`Blocker::Findings`).
    pub fn findings_to_approve(&self) -> Vec<&Finding> {
        self.findings
            .iter()
            .filter(|f| {
                f.round == self.review_round
                    && !f.overridden
                    && !f.muted
                    && !f.sent
                    && !f.unresolved()
            })
            .collect()
    }

    /// Unanswered intake questions.
    pub fn open_questions(&self) -> impl Iterator<Item = &Question> {
        self.questions.iter().filter(|q| q.answer.is_none())
    }
}

// ---- `mimir report` payloads (agent -> daemon) ----

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PlannedTask {
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub files: Vec<String>,
    /// 1-based worker number to group tasks onto one worker. Tasks without one get their
    /// own worker. Capped by the free worker slots.
    #[serde(default)]
    pub worker: Option<u8>,
    /// Model the orchestrator picked for this task (see [`model_alias`]). A worker with
    /// several tasks runs the strongest of them.
    #[serde(default)]
    pub model: Option<String>,
    /// Effort level the orchestrator picked for this task (see [`effort_alias`]). A worker
    /// with several tasks runs the highest of them.
    #[serde(default)]
    pub effort: Option<String>,
}

/// A follow-up plan the orchestrator sent after the build started (Build, Review or the
/// gate). The user confirms it (a new worker round in the same worktree) or declines it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PendingPlan {
    pub tasks: Vec<PlannedTask>,
    /// Unix secs when the orchestrator sent it.
    pub at: u64,
}

/// Model aliases the orchestrator may pick for workers, weakest first.
pub const MODELS: [&str; 3] = ["haiku", "sonnet", "opus"];

/// Normalize a model name to an alias in [`MODELS`]: "Sonnet", "claude-opus-5-5" and
/// "opus" all work. None for anything else.
pub fn model_alias(name: &str) -> Option<&'static str> {
    let n = name.trim().to_ascii_lowercase();
    MODELS.iter().copied().find(|m| n == *m || n.contains(m))
}

/// The strongest of some model aliases (by their order in [`MODELS`]).
pub fn strongest_model<'a>(models: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    models
        .into_iter()
        .filter_map(model_alias)
        .max_by_key(|m| MODELS.iter().position(|x| x == m))
}

/// Effort levels the orchestrator may pick for workers, lowest first.
pub const EFFORTS: [&str; 4] = ["low", "medium", "high", "max"];

/// Normalize an effort level to one of [`EFFORTS`] ("High", " max "). None for anything else.
pub fn effort_alias(name: &str) -> Option<&'static str> {
    let n = name.trim().to_ascii_lowercase();
    EFFORTS.iter().copied().find(|e| n == *e)
}

/// The highest of some effort levels (by their order in [`EFFORTS`]).
pub fn highest_effort<'a>(efforts: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    efforts
        .into_iter()
        .filter_map(effort_alias)
        .max_by_key(|e| EFFORTS.iter().position(|x| x == e))
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ReportQuestion {
    pub text: String,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ReportFinding {
    pub severity: Severity,
    /// The reviewer's own label (critical/major/minor/nit), if any.
    #[serde(default)]
    pub level: Option<String>,
    /// Worker name ("worker-2") or number ("2"). Missing: routed by file, else worker-1.
    #[serde(default)]
    pub worker: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    pub text: String,
}

/// What an agent reports with `mimir report <kind>`. The daemon knows the sender's role
/// from its pane id; a report from the wrong role is logged and ignored.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub enum Report {
    /// Orchestrator: what it figured out (and optionally a better title).
    Context {
        title: Option<String>,
        figured_out: Vec<String>,
        #[serde(default)]
        invariants: Vec<String>,
    },
    /// Orchestrator: blocking questions for the user.
    Ask { questions: Vec<ReportQuestion> },
    /// Orchestrator: the task split. Starts the build.
    Plan { tasks: Vec<PlannedTask> },
    /// Orchestrator: PR title/body for the gate.
    PrDraft { title: String, body: String },
    /// Worker: progress 0..=100 with a short note.
    Progress { pct: u8, note: String },
    /// Worker: task finished.
    Done { summary: String },
    /// Reviewer: findings for the current round (empty = approve).
    Findings { items: Vec<ReportFinding> },
    /// Reviewer: no blocking findings.
    Approve { note: Option<String> },
    /// Orchestrator: the base is merged into the run's branch (conflicts resolved, all
    /// committed); mimir can land it.
    MergeReady { note: Option<String> },
    /// Orchestrator: the base could not be merged in (needs the user).
    MergeFailed { reason: String },
    /// Any role: a line for the activity log.
    Log { text: String },
}

/// How the user answers intake questions.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnswerMode {
    /// Use the given answers.
    Answer,
    /// Let the orchestrator assume; assumptions are logged in the PR body.
    Assume,
    /// Reject the request (run is discarded).
    Reject,
}

/// User action at the gate.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub enum GateAction {
    /// Create the PR with this (possibly edited) title/body.
    Approve { title: String, body: String },
    /// Create it as a draft PR.
    Draft { title: String, body: String },
    /// Back to Build with a note for the workers.
    SendBack { note: String },
    /// Drop the run (worktree is archived).
    Discard,
}

/// Escalation decisions (blocking findings after the last round, or a failed step).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub enum EscalationAction {
    /// One more build/review round.
    ExtraRound,
    /// Go to the gate anyway (remaining findings are listed in the PR body).
    ToGate,
    /// Abort the run.
    Abort,
    /// Retry the failed syna review of the current round.
    RetryReview,
    /// Review the current round with the built-in reviewer pane instead of syna.
    BuiltinReview,
}

#[cfg(test)]
mod tests {
    #[test]
    fn effort_aliases() {
        use super::{effort_alias, highest_effort};
        assert_eq!(effort_alias(" High "), Some("high"));
        assert_eq!(effort_alias("ultra"), None);
        assert_eq!(highest_effort(["low", "max", "medium"]), Some("max"));
        assert_eq!(highest_effort(["nope"]), None);
    }

    #[test]
    fn reviewer_activity_records_and_trims() {
        let mut a = ReviewerActivity::default();
        assert!(!a.record("x".into(), 1), "no round yet");
        a.start_round(2, 10);
        assert_eq!((a.round, a.started_at), (2, 10));
        assert!(a.record("a".into(), 11));
        assert!(!a.record("a".into(), 11));
        assert!(a.record("a".into(), 12));
        assert_eq!(a.recent, ["a"]);
        assert_eq!(a.steps, 2);
        for i in 0..8 {
            a.record(format!("s{i}"), 20 + i);
        }
        assert_eq!(a.recent.len(), REVIEWER_TRAIL);
        assert_eq!(a.recent.last().unwrap(), "s7");
        assert_eq!(a.doing, "s7");
        a.finish(40);
        a.finish(50);
        assert_eq!(a.finished_at, Some(40));
        assert!(!a.record("z".into(), 60));
        a.start_round(3, 70);
        assert!(a.recent.is_empty() && a.finished_at.is_none() && a.steps == 0);
    }

    use super::*;

    #[test]
    fn detects_linear() {
        assert_eq!(
            Source::detect("LIN-123"),
            Source::Linear {
                key: "LIN-123".into()
            }
        );
        assert_eq!(
            Source::detect("https://linear.app/acme/issue/abc-42/fix-the-thing"),
            Source::Linear {
                key: "ABC-42".into()
            }
        );
        assert_eq!(Source::detect("Fix LIN-123 please"), Source::Text);
        assert_eq!(Source::detect("lin-123"), Source::Text);
    }

    #[test]
    fn labels() {
        let mut r = Run::new(
            "abcdef".into(),
            "p".into(),
            "Add rate limiting\nmore".into(),
        );
        assert_eq!(r.title, "Add rate limiting");
        assert_eq!(r.short_id(), "r-abcd");
        assert_eq!(r.label(), "queued");
        r.set_stage(Stage::Build, 10);
        assert_eq!(r.label(), "build");
        r.blocker = Some(Blocker::Questions);
        assert_eq!(r.label(), "needs you");
        r.blocker = Some(Blocker::Gate);
        assert_eq!(r.label(), "gate");
        r.review_halt = Some(ReviewHalt::BudgetReached);
        assert_eq!(r.label(), "budget reached");
        r.review_halt = Some(ReviewHalt::Stalled);
        assert_eq!(r.label(), "stalled");
        r.review_halt = None;
        r.blocker = None;
        r.waiting_panes = vec!["p".into()];
        assert!(r.needs_you());
        assert_eq!(r.label(), "needs you");
    }

    #[test]
    fn open_findings_are_current_round_roots() {
        let mk = |id: &str, round: u8, repeat_of: Option<&str>| Finding {
            id: id.into(),
            severity: Severity::Blocking,
            worker: None,
            file: None,
            line: None,
            text: id.into(),
            round,
            overridden: false,
            sent: true,
            repeat_of: repeat_of.map(Into::into),
            level: None,
            muted: false,
        };
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.review_round = 3;
        r.findings = vec![
            mk("a", 1, None),
            mk("b", 1, None),
            mk("b2", 2, Some("b")),
            mk("b3", 3, Some("b")),
            mk("c3", 3, None),
            mk("b4", 3, Some("b")),
        ];
        let ids: Vec<_> = r.open_findings().iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["b", "c3"]);
    }

    #[test]
    fn shown_round_and_budget() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.review_round = 5;
        r.round_base = 3;
        assert_eq!(r.shown_round(), 2);
        assert!(r.budget_used(2) && !r.budget_used(3));
        r.round_base = 7;
        assert_eq!(r.shown_round(), 0);
    }

    #[test]
    fn stuck_is_a_subset_of_needs_you() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.set_stage(Stage::Review, 10);
        assert!(!r.stuck());
        r.blocker = Some(Blocker::Escalation);
        assert!(r.stuck() && r.needs_you());
        r.blocker = None;
        r.waiting_panes = vec!["p".into()];
        assert!(r.stuck() && r.needs_you());
        r.waiting_panes.clear();
        for b in [Blocker::Gate, Blocker::Questions, Blocker::Findings] {
            r.blocker = Some(b);
            assert!(r.needs_you() && !r.stuck());
        }
        r.blocker = Some(Blocker::Gate);
        for h in [ReviewHalt::BudgetReached, ReviewHalt::Stalled] {
            r.review_halt = Some(h);
            assert!(r.needs_you() && r.stuck());
        }
        r.review_halt = None;
        r.blocker = None;
        r.pending_plan = Some(PendingPlan {
            tasks: vec![],
            at: 0,
        });
        assert!(r.needs_you() && !r.stuck());
        r.pending_plan = None;
        r.blocker = Some(Blocker::Escalation);
        r.set_stage(Stage::Failed, 20);
        assert!(!r.stuck());
    }

    #[test]
    fn run_without_inbox_deserializes() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.inbox.push(InboxMessage {
            from: "a".into(),
            text: "t".into(),
            at: 1,
        });
        let mut v = serde_json::to_value(&r).unwrap();
        v.as_object_mut().unwrap().remove("inbox");
        let back: Run = serde_json::from_value(v).unwrap();
        assert!(back.inbox.is_empty());
    }

    #[test]
    fn run_without_archived_deserializes() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.archived = true;
        let mut v = serde_json::to_value(&r).unwrap();
        v.as_object_mut().unwrap().remove("archived");
        let back: Run = serde_json::from_value(v).unwrap();
        assert!(!back.archived);
    }

    #[test]
    fn closed_runs() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.stage = Stage::Done;
        assert!(r.stage.is_finished() && !r.is_closed());
        r.archived = true;
        assert!(r.is_closed());
        r.archived = false;
        for st in [Stage::Failed, Stage::Discarded] {
            r.stage = st;
            assert!(r.is_closed());
        }
    }

    #[test]
    fn in_place_defaults_to_false() {
        let r = Run::new("abcdef".into(), "p".into(), "x".into());
        let mut v = serde_json::to_value(&r).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("in_place");
        o.remove("round_base");
        o.remove("pending_plan");
        o.remove("reviewer");
        o.remove("syna");
        o.remove("review_halt");
        o.remove("halt_note");
        o.remove("sent_tracked");
        o.remove("reviewed_diff");
        o.remove("diff_check");
        o.remove("rework_prompts");
        let back: Run = serde_json::from_value(v).unwrap();
        assert_eq!(back.review_halt, None);
        assert!(back.halt_note.is_empty() && !back.sent_tracked);
        let dc: DiffCheck = serde_json::from_str(r#"{"full":true}"#).unwrap();
        assert!(dc.full && !dc.forced);
        assert_eq!(back.reviewed_diff, None);
        assert_eq!(back.diff_check, None);
        let f: Finding =
            serde_json::from_str(r#"{"id":"f","severity":"Blocking","text":"t","round":1}"#)
                .unwrap();
        assert!(!f.sent && f.repeat_of.is_none() && !f.unresolved());
        assert!(!back.in_place);
        assert_eq!(back.reviewer, RunReviewer::Builtin);
        assert_eq!(back.syna, SynaLink::default());
        assert_eq!(back.round_base, 0);
        assert_eq!(back.pending_plan, None);
    }

    #[test]
    fn run_reviewer_serde() {
        assert_eq!(
            serde_json::to_string(&RunReviewer::Syna).unwrap(),
            "\"syna\""
        );
        let r: RunReviewer = serde_json::from_str("\"builtin\"").unwrap();
        assert_eq!(r, RunReviewer::Builtin);
        assert_eq!(RunReviewer::Builtin.label(), "built-in");
        let l: SynaLink = serde_json::from_str("{\"review_id\":\"r-1\"}").unwrap();
        assert_eq!(l.review_id.as_deref(), Some("r-1"));
        assert_eq!(l.round, 0);
    }

    #[test]
    fn pending_plan_needs_you() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.set_stage(Stage::Gate, 10);
        r.blocker = Some(Blocker::Gate);
        assert_eq!(r.label(), "gate");
        r.pending_plan = Some(PendingPlan {
            tasks: vec![],
            at: 10,
        });
        assert!(r.needs_you());
        assert_eq!(r.label(), "needs you");
    }

    #[test]
    fn agent_question_needs_you() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.set_stage(Stage::Build, 10);
        assert!(!r.needs_you());
        r.agent_questions.push(AgentQuestion {
            pane_id: "w1".into(),
            kind: AskKind::Dialog,
            text: "Which table?".into(),
            options: vec!["a".into(), "b".into()],
            at: 11,
        });
        assert!(r.needs_you());
        assert_eq!(r.label(), "needs you");
        assert_eq!(r.agent_question("w1").unwrap().text, "Which table?");
        assert!(r.agent_question("w2").is_none());
        // Older state without the field still loads.
        let mut v = serde_json::to_value(&r).unwrap();
        v.as_object_mut().unwrap().remove("agent_questions");
        let back: Run = serde_json::from_value(v).unwrap();
        assert!(back.agent_questions.is_empty());
        // A landed run still needs you while an agent asks (its orchestrator lives on);
        // an archived or ended one does not.
        r.set_stage(Stage::Done, 12);
        assert!(r.needs_you());
        r.archived = true;
        assert!(!r.needs_you());
        r.archived = false;
        r.set_stage(Stage::Failed, 13);
        assert!(!r.needs_you());
    }

    #[test]
    fn tokens_by_agent_orders_and_sums() {
        use crate::usage::TokenTotals;
        let tt = |o: u64| TokenTotals {
            output: o,
            ..Default::default()
        };
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        for (pane, name, o) in [
            ("p1", "reviewer", 1),
            ("p2", "worker-10", 2),
            ("p3", "worker-2", 4),
            ("p4", "reviewer", 8),
            ("p5", "orchestrator", 16),
            ("p6", "zzz", 32),
        ] {
            r.tokens.insert(
                pane.into(),
                AgentTokens {
                    agent: name.into(),
                    totals: tt(o),
                },
            );
        }
        let v = r.tokens_by_agent();
        let names: Vec<_> = v.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            ["orchestrator", "worker-2", "worker-10", "reviewer", "zzz"]
        );
        assert_eq!(v[3].1.output, 9);
        assert_eq!(r.token_total().output, 63);
    }

    #[test]
    fn record_tokens_detects_changes() {
        use crate::usage::TokenTotals;
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.orchestrator_pane = Some("o".into());
        let t = TokenTotals {
            output: 5,
            ..Default::default()
        };
        assert!(r.record_tokens("o", t.clone(), 1_000));
        assert!(!r.record_tokens("o", t, 1_100));
        assert_eq!(r.token_history.len(), 1, "unchanged totals add no sample");
        assert_eq!(
            r.token_history[0],
            TokenSample {
                at: 1_000,
                total: 5,
                output: 5
            }
        );
        assert_eq!(r.tokens["o"].agent, "orchestrator");
        // Pane no longer known: the recorded name is kept.
        r.orchestrator_pane = None;
        let t2 = TokenTotals {
            output: 6,
            ..Default::default()
        };
        assert!(r.record_tokens("o", t2, 1_200));
        assert_eq!(r.tokens["o"].agent, "orchestrator");
        assert_eq!(r.token_history.len(), 2);
        // Older state without the fields still loads.
        let mut v = serde_json::to_value(&r).unwrap();
        v.as_object_mut().unwrap().remove("tokens");
        v.as_object_mut().unwrap().remove("token_history");
        let back: Run = serde_json::from_value(v).unwrap();
        assert!(back.tokens.is_empty());
        assert!(back.token_history.is_empty());
    }

    fn tok(output: u64) -> crate::usage::TokenTotals {
        crate::usage::TokenTotals {
            output,
            ..Default::default()
        }
    }

    #[test]
    fn token_history_coalesces_within_a_minute() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        assert!(r.record_tokens("o", tok(1), 1_000));
        assert!(r.record_tokens("o", tok(2), 1_030));
        assert_eq!(r.token_history.len(), 1);
        assert_eq!(r.token_history[0].total, 2);
        assert_eq!(r.token_history[0].at, 1_000, "keeps the bucket's start");
        assert!(r.record_tokens("o", tok(3), 1_059));
        assert_eq!(r.token_history.len(), 1);
        assert!(r.record_tokens("o", tok(4), 1_060));
        assert_eq!(r.token_history.len(), 2);
        assert_eq!(r.token_history[1].total, 4);
    }

    #[test]
    fn token_history_is_bounded() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        for i in 1..=2_000u64 {
            assert!(r.record_tokens("o", tok(i), i * 100));
            assert!(r.token_history.len() <= TOKEN_HISTORY_MAX);
        }
        let last = r.token_history.last().unwrap();
        assert_eq!((last.at, last.total), (200_000, 2_000));
        assert!(r.token_history.windows(2).all(|w| w[0].at < w[1].at));
        assert!(r.token_history.len() > TOKEN_HISTORY_MAX / 2);
    }

    #[test]
    fn token_buckets_sum_to_the_spent_tokens() {
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        assert_eq!(r.token_buckets(5, 1_000), vec![0; 5]);
        for (i, o) in [10u64, 30, 30, 100, 160].into_iter().enumerate() {
            r.record_tokens("o", tok(o), 1_000 + i as u64 * 100);
        }
        let b = r.token_buckets(4, 1_500);
        assert_eq!(b.len(), 4);
        assert_eq!(b.iter().sum::<u64>(), 160 - 10);
        assert_eq!(b, vec![20, 0, 70, 60]);
        assert_eq!(r.token_buckets(0, 1_500), Vec::<u64>::new());
        // `now` equal to the last sample still lands everything in range.
        assert_eq!(r.token_buckets(3, 1_400).iter().sum::<u64>(), 150);
    }
}
