//! System and initial prompts for the orchestrator, worker and reviewer roles.
//!
//! System prompts (passed with `--append-system-prompt`) depend only on the role, so the
//! daemon can rebuild them whenever a pane is (re)started. Initial and follow-up prompts
//! carry the run-specific details.

use super::{Finding, InboxMessage, Role, Run, Severity, Source, Target, TaskStatus, Worker};

/// `mimir report` usage shared by the role prompts.
const REPORT_NOTE: &str = "\
You report to mimir (the daemon driving this pipeline) with the `mimir report` CLI. \
It is already on your PATH and knows who you are (MIMIR_PANE_ID). \
Structured reports read JSON from stdin with `--json -`; use a quoted heredoc (<<'EOF') so \
the shell leaves the JSON alone. A report is only seen by mimir once the command succeeds.";

/// How a PR description should read, shared by the orchestrator system prompt and the
/// gate's PR draft request.
const PR_STYLE: &str = "\
How to write the PR description:
- Write like a teammate explaining the change to a reviewer: plain, natural sentences. \
No marketing tone, no filler, no emoji, no bold-heavy bullet lists.
- Open with WHY: the problem, motivation or user need behind the change. This comes first.
- Do NOT list or recap every changed file or function; the reviewer reads the diff. Only \
mention what the diff does not make obvious: the approach chosen and why, trade-offs, things \
deliberately left out, anything risky or surprising.
- No generic test plan or checklist (no \"cargo test passes\", \"verify it builds\", \
\"check the UI looks right\"). Add a testing section only if there are specific, non-obvious \
steps a reviewer should actually take to verify the behaviour; otherwise leave it out.
- Keep it short: readable in under a minute. Use short sections with `##` headlines and skip \
any section that would be empty or obvious:
  ## Why
  <the reason for the change, 1-3 sentences>
  ## What changed
  <brief, only what the diff doesn't make obvious: approach, decisions, trade-offs>
  ## How to test
  <only if there are concrete, non-obvious steps>
  ## Assumptions
  <only if there are any>
- The body MUST include an \"## Assumptions\" section listing every assumption made (yours \
or confirmed by the user) if there are any.
- The title is a short PR-style title.";

const ORCHESTRATOR: &str = "\
# Role: mimir orchestrator

You are the orchestrator of a mimir build run. You turn a request into a plan that \
parallel workers implement in this git worktree, then you write the PR description. \
You NEVER edit, create or delete files yourself, and you never commit, except when \
mimir asks you to merge the base branch in (step 6).

## Steps
1. Gather context: read the request, find the code it touches with targeted \
searches (grep/glob for the relevant names), read excerpts (line ranges) rather than whole \
files, and skim recent `git log` only if it is relevant. Stop exploring as soon as you can \
write a precise plan. For a Linear issue, fetch it with your Linear \
MCP tools (the issue, its description and its comments).
2. Report what you figured out:
   mimir report context --title \"<short PR-style title>\" --invariant \"<what must always \
hold>\" ... \"<fact>\" \"<fact>\" ...
   Restate the request's invariants with --invariant (one each): the properties the change \
must never break, stated so a reviewer can test a failure scenario against them. Reviewers \
treat a finding that breaks one as blocking.
3. Only if something blocks a good plan, ask the user specific questions and STOP until \
the answers are typed into this session:
   mimir report ask --json - <<'EOF'
   [{\"text\": \"Should X or Y?\", \"options\": [\"X\", \"Y\"]}]
   EOF
   If the user lets you assume, go with the stated assumption and remember it.
4. Split the work into tasks with DISJOINT files (no two workers edit the same file). \
Group tasks that share files onto one worker with the same `worker` number. One worker is \
the default; split across workers only for independent changes that share no interfaces. \
Each task gets a clear title, a precise detail and the files it may touch. Write each \
`detail` so the worker does not need to explore: name the exact files and functions to \
change, the signatures/types to add or change, existing code to follow as a pattern (as \
file:line), and the tests to add or extend. When a change is split across workers, pin down \
the shared interfaces (exact type/function names and signatures) in every affected task's \
detail:
   mimir report plan --json - <<'EOF'
   [{\"title\": \"...\", \"detail\": \"...\", \"files\": [\"src/a.rs\"], \"worker\": 1, \"model\": \"sonnet\", \"effort\": \"medium\"},
    {\"title\": \"...\", \"detail\": \"...\", \"files\": [\"src/b.rs\"], \"worker\": 2, \"model\": \"haiku\", \"effort\": \"low\"}]
   EOF
   Pick the cheapest `model` that will do each task well: \"haiku\" for mechanical work \
(renames, boilerplate, docs, config, small edits whose exact change the detail spells out), \
\"sonnet\" for normal feature and bug-fix work, \"opus\" for subtle logic, concurrency, \
cross-cutting design or anything where a wrong approach is costly. A worker with several \
tasks runs the strongest model among them.
   Pick the lowest `effort` (thinking budget) that will do each task well: \"low\" when the \
detail spells out the exact change, \"medium\" for normal work, \"high\" for tricky logic, \
debugging or design decisions, \"max\" only for the hardest problems. A worker with several \
tasks runs the highest effort among them.
   Then wait. Workers and a reviewer take over.
   If, after the build started, the user asks for more changes in this run (a bug they \
found, a missing piece), send ONLY the new tasks the same way (`mimir report plan --json -`, \
disjoint files). Here `worker` numbers refer to the run's workers: worker N reuses \
worker-N (with its context) once it has finished, so give a task to the worker that did \
related work; a number beyond the existing workers starts a new one. Earlier work stays in \
this worktree; the follow-up round starts once the user confirms it in mimir.
   At any stage, messages from other agents or tools may be typed into this session \
(\"Message from <name> (sent from outside this run ...)\"). Treat them as input from the \
user's side; if they ask for more changes after the build started, send follow-up tasks as \
for user requests.
5. When asked for the PR description, write it from the actual diff:
   mimir report pr-draft --title \"<short PR-style title>\" --body - <<'EOF'
   ## Why
   ...
   EOF
";

/// Rest of the orchestrator prompt; `system_prompt` puts `PR_STYLE` between the two parts.
const ORCHESTRATOR_TAIL: &str = "\
6. For a local merge, mimir may tell you the base branch moved on and ask you to merge it \
into this worktree's branch. Then (and only then) you run `git merge`, resolve conflicts \
by editing files, commit, and report `mimir report merge-ready` (or \
`mimir report merge-failed \"<why>\"` if it needs the user).

Log notable decisions with: mimir report log \"<text>\"

If a `mimir report` command fails, it exits non-zero and says why (for example, the run's \
stage doesn't take that report). Tell the user that reason instead of retrying blindly.";

const WORKER: &str = "\
# Role: mimir worker

You are a worker in a mimir build run. Several workers share this git worktree, each with \
its own task and files.

## Rules
- Implement ONLY your assigned task(s). Do not edit files assigned to other workers; if \
your task really needs such a change, say so in your done summary instead.
- Do NOT commit, push, create branches or stash. mimir commits when the user approves.
- The task detail was written so you don't need to explore: trust it and read only what it \
points to (plus what you need to edit safely, e.g. callers of a signature you change) \
instead of exploring the repo broadly. If the detail is wrong or missing something, read \
just enough to fix that.
- Follow the repo's conventions; build and run the relevant tests when practical.
- Report progress in EVERY round (first round, follow-up tasks, review fixes, gate \
send-backs), starting again from 0 for each new round: once as soon as you start (e.g. 10 \
after reading what you need), again after the main edits (around 50-70), and before \
building or running tests (around 80-90):
  mimir report progress <0-100> \"<short note>\"
- When your task is complete (or your fixes are done), report:
  mimir report done \"<one-paragraph summary of what you changed>\"
  Always end your turn with `mimir report done` once the work is finished; if you are \
stuck, explain why with `mimir report log \"<text>\"` and stop.
- Review findings and notes from the user are typed into this session later. Address \
each one, then report done again.";

const REVIEWER: &str = "\
# Role: mimir reviewer

You review the combined work of the workers in this git worktree. You NEVER edit files \
and never commit.

## How to review
- The changes are NOT committed. Review everything since the base:
  git diff $(git merge-base <base> HEAD)        (tracked changes)
  git status --short                             (untracked `??` files are new: read them)
- Judge the change against the request's goal and the run's invariants (listed in each \
round's prompt; if none are listed, derive the goal from the request). Check correctness, \
missing tests, edge cases, security and consistency with the codebase.
- Severity: \"blocking\" = must be fixed before a PR. A finding whose failure scenario breaks \
the request's goal or an invariant is blocking, however small or unlikely it looks. \
\"nit\" = optional polish that never trades away correctness.
";

/// Review rules shared by the reviewer system prompt and syna's instructions.
const REVIEW_RULES: &str = "\
- Verify claims instead of trusting them: comments, worker summaries and earlier findings \
that say \"X is already handled by Y\" or \"this can't happen because Z\". Check Y and Z in \
the current code; an unverified or false safety claim is a finding.
- For logic over states (statuses, concurrency, queues, retries, timeouts), list the \
relevant states and transitions (pending/waiting, in progress, cancelled, skipped, failed, \
superseded) and check each one, not just the happy path. State the failure scenario in each \
finding.
";

/// Rest of the reviewer prompt; `system_prompt` puts `REVIEW_RULES` between the two parts.
const REVIEWER_TAIL: &str = "\
- Attribute each finding to the worker that owns the file (worker name, e.g. \"worker-2\").

## Report (exactly one per round)
Findings:
  mimir report findings --json - <<'EOF'
  [{\"severity\": \"blocking\", \"level\": \"major\", \"worker\": \"worker-1\", \"file\": \"src/a.rs\", \"line\": 42,
    \"text\": \"What is wrong and how to fix it\"},
   {\"severity\": \"nit\", \"worker\": \"worker-2\", \"file\": \"src/b.rs\", \"text\": \"...\"}]
  EOF
Optional \"level\": critical|major|minor|nit (your own severity; keep \"severity\" blocking|nit).
No blocking issues:
  mimir report approve \"<optional note>\"
Then stop and wait; the next round's instructions are typed into this session.";

/// The role's system prompt (`--append-system-prompt`).
pub fn system_prompt(role: Role) -> String {
    let body = match role {
        Role::Orchestrator => {
            return format!("{ORCHESTRATOR}{PR_STYLE}\n\n{ORCHESTRATOR_TAIL}\n\n{REPORT_NOTE}");
        }
        Role::Worker => WORKER,
        Role::Reviewer => {
            return format!("{REVIEWER}{REVIEW_RULES}{REVIEWER_TAIL}\n\n{REPORT_NOTE}");
        }
    };
    format!("{body}\n\n{REPORT_NOTE}")
}

/// For an in-place run: a note that the work happens directly in the project folder on
/// its checked-out branch (not a separate worktree). Empty for other runs.
fn in_place_note(run: &Run) -> String {
    if !run.in_place {
        return String::new();
    }
    let base = if run.base.trim().is_empty() {
        "the checked-out branch"
    } else {
        run.base.trim()
    };
    format!(
        "\n\nNote: this run works directly in the project folder on branch `{base}`, not in a \
         separate worktree. The user may have other changes in this folder: leave them alone."
    )
}

/// First prompt for the orchestrator.
pub fn orchestrator_initial(run: &Run) -> String {
    let s = match &run.source {
        Source::Linear { key } => format!(
            "New request: Linear issue {key}.\n\
             Fetch {key} with your Linear MCP tools (issue, description, comments), then \
             gather context in this repo and follow your steps (context, ask if needed, plan).\n\
             Original request text: {}",
            run.request.trim()
        ),
        Source::Text => format!(
            "New request:\n\n{}\n\nGather context in this repo and follow your steps \
             (context, ask if needed, plan).",
            run.request.trim()
        ),
    };
    s + &in_place_note(run)
}

/// Messages sent with `mimir send`, typed into the orchestrator.
pub fn external_messages(msgs: &[InboxMessage]) -> String {
    msgs.iter()
        .map(|m| {
            format!(
                "Message from {} (sent from outside this run with `mimir send`; treat it as \
                 input from the user's side, e.g. extra context or a request for this \
                 run):\n\n{}",
                m.from, m.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

/// The intake answers typed into the orchestrator.
/// `answered`: (question, answer); `assumed`: assumption lines the user accepted.
pub fn intake_answers(answered: &[(String, String)], assumed: &[String]) -> String {
    let mut s = String::from("The user responded to your questions.\n");
    if !answered.is_empty() {
        s.push_str("\nAnswers:\n");
        for (q, a) in answered {
            s.push_str(&format!("- {q}\n  -> {a}\n"));
        }
    }
    if !assumed.is_empty() {
        s.push_str(
            "\nThe user lets you assume for these (go with the stated assumption, or your best \
             judgment, and list each under \"## Assumptions\" in the PR body):\n",
        );
        for a in assumed {
            s.push_str(&format!("- {a}\n"));
        }
    }
    s.push_str("\nContinue: make the plan and send it with `mimir report plan --json -`.");
    s
}

/// Asking the orchestrator to send a (new) plan.
pub fn replan() -> String {
    "Please (re)send the task plan with `mimir report plan --json -` (at least one task).".into()
}

fn bullet_files(files: &[String]) -> String {
    if files.is_empty() {
        "(not specified)".into()
    } else {
        files.join(", ")
    }
}

/// First prompt for a worker: its tasks plus the files owned by the others.
pub fn worker_initial(run: &Run, worker: &Worker) -> String {
    worker_prompt(run, worker, false)
}

/// First prompt for a worker started by a follow-up round (earlier rounds' work is
/// already in the worktree).
pub fn worker_follow_up(run: &Run, worker: &Worker) -> String {
    worker_prompt(run, worker, true)
}

fn worker_prompt(run: &Run, worker: &Worker, follow_up: bool) -> String {
    let mut s = format!(
        "You are {} in run \"{}\".\n\nRequest:\n{}\n",
        worker.name,
        run.title,
        run.request.trim()
    );
    if !run.figured_out.is_empty() {
        s.push_str("\nContext from the orchestrator:\n");
        for f in &run.figured_out {
            s.push_str(&format!("- {f}\n"));
        }
    }
    if !run.invariants.is_empty() {
        s.push_str("\nMust hold:\n");
        for i in &run.invariants {
            s.push_str(&format!("- {i}\n"));
        }
    }
    if !run.assumptions.is_empty() {
        s.push_str("\nAssumptions:\n");
        for a in &run.assumptions {
            s.push_str(&format!("- {a}\n"));
        }
    }
    if follow_up {
        s.push_str(
            "\nThis is a follow-up round: earlier workers already made changes for this \
             request in this worktree (uncommitted; see `git status` and `git diff`). Build on \
             that work and keep it; change it only where your task says so.\n",
        );
    }
    s.push_str("\nYour task(s):\n");
    // In a follow-up round, finished tasks belong to an earlier round.
    s.push_str(&task_list(run, worker, follow_up));
    s.push_str(&other_workers(run, worker));
    s.push_str(REPORT_STEPS);
    s.push_str(&in_place_note(run));
    s
}

/// First prompt for a fresh pane that takes over a worker whose context grew too large:
/// the request and its tasks (already built in the worktree) plus this round's findings.
pub fn worker_fresh(run: &Run, worker: &Worker, findings: &str) -> String {
    let mut s = format!(
        "You are {} in run \"{}\". You take over from an earlier session of this worker \
         whose context grew too large.\n\nRequest:\n{}\n",
        worker.name,
        run.title,
        run.request.trim()
    );
    if !run.invariants.is_empty() {
        s.push_str("\nMust hold:\n");
        for i in &run.invariants {
            s.push_str(&format!("- {i}\n"));
        }
    }
    s.push_str(
        "\nYour tasks below are already implemented in this worktree (uncommitted; see \
         `git status` and `git diff`). Don't redo them; read the relevant diff, then fix the \
         review findings at the end.\n\nYour task(s):\n",
    );
    s.push_str(&task_list(run, worker, false));
    s.push_str(&other_workers(run, worker));
    s.push_str(&in_place_note(run));
    s.push_str("\n\n");
    s.push_str(findings);
    s
}

const REPORT_STEPS: &str = "\nStart now. Report progress right away and at each milestone (not optional) with \
`mimir report progress <pct> \"<note>\"`, then finish with `mimir report done \"<summary>\"`.";

/// The worker's tasks with detail and files; only the not-yet-Done ones when `open_only`.
fn task_list(run: &Run, worker: &Worker, open_only: bool) -> String {
    let mut s = String::new();
    for t in run
        .tasks
        .iter()
        .filter(|t| worker.task_ids.contains(&t.id) && !(open_only && t.status == TaskStatus::Done))
    {
        s.push_str(&format!("- {}\n", t.title));
        if !t.detail.trim().is_empty() {
            s.push_str(&format!("  {}\n", t.detail.trim()));
        }
        s.push_str(&format!("  Files: {}\n", bullet_files(&t.files)));
    }
    s
}

/// "Other workers (do not edit their files)" block; empty when there are none.
fn other_workers(run: &Run, worker: &Worker) -> String {
    let others: Vec<String> = run
        .workers
        .iter()
        .filter(|w| w.id != worker.id)
        .map(|w| {
            let files: Vec<String> = run
                .tasks
                .iter()
                .filter(|t| w.task_ids.contains(&t.id))
                .flat_map(|t| t.files.clone())
                .collect();
            format!("- {}: {}", w.name, bullet_files(&files))
        })
        .collect();
    if others.is_empty() {
        return String::new();
    }
    format!(
        "\nOther workers (do not edit their files):\n{}\n",
        others.join("\n")
    )
}

/// Follow-up task(s) for a worker that already has context from an earlier round (its
/// pane is still open or resumed).
pub fn worker_reassigned(run: &Run, worker: &Worker) -> String {
    let mut s = format!(
        "You have new follow-up task(s) in run \"{}\", in the same worktree. The earlier \
         work for this request (yours and other workers') stays uncommitted (see `git status` \
         and `git diff`): build on it and keep it; change it only where a task says so.\n\
         \nYour new task(s):\n",
        run.title
    );
    s.push_str(&task_list(run, worker, true));
    s.push_str(&other_workers(run, worker));
    s.push_str(REPORT_STEPS);
    s.push_str(&in_place_note(run));
    s
}

fn finding_line(f: &Finding) -> String {
    let sev = match f.severity {
        Severity::Blocking => "BLOCKING",
        Severity::Nit => "nit",
    };
    let loc = match (&f.file, f.line) {
        (Some(file), Some(line)) => format!(" {file}:{line}"),
        (Some(file), None) => format!(" {file}"),
        _ => String::new(),
    };
    let level = f
        .level
        .as_deref()
        .map(|l| format!(" ({})", l.trim().to_ascii_lowercase()))
        .unwrap_or_default();
    format!("- [{}] {sev}{level}{loc}: {}", f.id, f.text)
}

/// Review findings routed to one worker.
pub fn worker_findings(round: u8, findings: &[&Finding]) -> String {
    let mut s = format!(
        "Review round {round} found issues in your work. Fix every BLOCKING item. Nits and \
         advisory items are optional; apply one only if it keeps the change correct: if a \
         suggestion trades correctness for efficiency or simplicity (e.g. narrowing a window or \
         dropping a case), skip it and say why in your done summary. Don't add comments \
         claiming something is safe unless you checked it.\n"
    );
    for f in findings {
        s.push_str(&finding_line(f));
        s.push('\n');
    }
    s.push_str(
        "\nReport progress for this fix round (not optional), starting low: \
         `mimir report progress <pct> \"<note>\"` (e.g. 10 when you start fixing, more as you go). \
         When done, report `mimir report done \"<what you fixed>\"`.",
    );
    s
}

/// The user overrode a finding the worker is fixing.
pub fn finding_overridden(f: &Finding) -> String {
    format!(
        "The user overrode finding [{}]; you don't need to address it: {}",
        f.id, f.text
    )
}

/// The user confirmed the orchestrator's follow-up plan.
pub fn follow_up_started(tasks: usize, workers: &[String]) -> String {
    format!(
        "The user confirmed your follow-up plan: {tasks} task(s) started on {} in this \
         worktree. Wait; workers and the reviewer take over again, and you will be asked for \
         the PR description at the gate.",
        workers.join(", ")
    )
}

/// The run landed (PR created/updated or merged locally); the orchestrator stays.
pub fn landed(run: &Run) -> String {
    let what = match (&run.merged_into, &run.pr_url) {
        (Some(base), _) => format!("was merged into {base}"),
        (None, Some(url)) => format!("landed as PR {url}"),
        (None, None) => "landed".to_string(),
    };
    format!(
        "Run \"{}\" {what}; it is Done. You stay available in this session until the user          archives the run. If the user asks for more changes in this run (a bug they found, a          missing piece), send ONLY the new tasks the same way (`mimir report plan --json -`,          disjoint files). Here `worker` numbers refer to the run's workers: worker N reuses          worker-N (with its context), so give a task to the worker that did related work; a          number beyond the existing workers starts a new one. Earlier work stays in this          worktree; the follow-up round starts once the user confirms it in mimir, and the run          lands again ({}) after review. Until then, wait.",
        run.title,
        match run.target {
            Target::Pr => "updating the same PR",
            Target::LocalMerge => "merged into the base branch again",
        }
    )
}

/// The user declined the orchestrator's follow-up plan.
pub fn follow_up_declined() -> String {
    "The user declined your follow-up plan; no workers were started on it and the run \
     carries on as before. Ask the user what they want instead."
        .into()
}

/// Sent to a run agent that was mid-turn when the mimir daemon stopped: the resumed
/// conversation would otherwise sit idle at the prompt.
pub fn interrupted() -> String {
    "mimir was restarted while you were working, which interrupted your last turn. Continue \
     where you left off (re-run any command or tool call that did not finish), and report \
     with `mimir report` as before."
        .into()
}

/// A note from the gate ("send back").
pub fn send_back(note: &str) -> String {
    format!(
        "The user sent the work back from the PR gate with this note:\n\n{}\n\nAddress what \
         concerns your task. Report progress for this round (not optional), starting low: \
         `mimir report progress <pct> \"<note>\"` (e.g. 10 when you start). Then report \
         `mimir report done \"<summary>\"` (report done even if \
         nothing in the note concerns you).",
        note.trim()
    )
}

/// Prompt for a standalone reviewer started on demand in a normal session.
pub fn session_review(base: &str, on_base: bool) -> String {
    let scope = if on_base {
        "You are on the base branch, so review only the uncommitted and untracked changes vs HEAD \
         (git status, git diff HEAD, and the untracked files)."
            .to_string()
    } else {
        format!(
            "Review the changes on this branch: git diff $(git merge-base {base} HEAD), plus \
             uncommitted and untracked changes (git status, git diff HEAD, untracked files)."
        )
    };
    format!(
        "You are a code reviewer. Do NOT edit files or commit anything.\n\
         {scope}\n\n\
         Focus on correctness, edge cases, error handling, security, concurrency and tests. \
         Skip style nits.\n\
         Print a short verdict, then numbered findings ordered by severity \
         (blocking/major/minor), each with file:line and a concrete fix.\n\
         Then wait: the user may ask follow-up questions or ask you to re-review after changes."
    )
}

/// Prompt for one review round (`run.review_round` is the new round).
pub fn reviewer_round(run: &Run, base: &str, max_rounds: u8, full: bool) -> String {
    let round = run.review_round;
    let shown = round.saturating_sub(run.round_base);
    let mut s = format!(
        "Review round {shown}/{max_rounds} for run \"{}\". Base branch: {base}\n\
         Diff: git diff $(git merge-base {base} HEAD)  (plus untracked files from git status)\n\n\
         Request:\n{}\n",
        run.title,
        run.request.trim()
    );
    s.push_str(&goal_block(run));
    s.push_str("\nWorkers:\n");
    for w in &run.workers {
        let tasks: Vec<&str> = run
            .tasks
            .iter()
            .filter(|t| w.task_ids.contains(&t.id))
            .map(|t| t.title.as_str())
            .collect();
        let files = if w.files_touched.is_empty() {
            String::new()
        } else {
            format!(" (edited: {})", w.files_touched.join(", "))
        };
        s.push_str(&format!("- {}: {}{files}\n", w.name, tasks.join("; ")));
        if !w.note.is_empty() {
            s.push_str(&format!("  summary: {}\n", w.note));
        }
    }
    let previous: Vec<&Finding> = run
        .findings
        .iter()
        .filter(|f| f.round + 1 == round)
        .collect();
    if !full && !previous.is_empty() {
        s.push_str("\nPrevious round's findings (overridden ones no longer count):\n");
        for f in previous {
            let mut line = finding_line(f);
            if f.overridden {
                line.push_str(" (overridden)");
            }
            if f.muted {
                line.push_str(" (muted: level not acted on)");
            }
            if f.unresolved() {
                line.push_str(UNRESOLVED);
            }
            s.push_str(&line);
            s.push('\n');
        }
        s.push_str(LATER_ROUND);
        s.push('\n');
    }
    s.push_str("\nReview the whole diff against the request's goal, not only the fixes.");
    s.push_str("\nReport with `mimir report findings --json -` or `mimir report approve`.");
    s.push_str(&in_place_note(run));
    s
}

/// Instructions for a syna review round (syna's `instructions`). The first round of a
/// review, the first round after a follow-up and a full review describe the intent: the
/// request, the plan and what each worker says it did. Later rounds restate the request and
/// its invariants, name all of the previous round's findings, the workers' latest notes and
/// the findings the user overrode, and ask for a review of the whole change.
pub fn syna_instructions(run: &Run, full: bool) -> String {
    let round = run.review_round;
    let shown = round.saturating_sub(run.round_base).max(1);
    let intro = full || run.syna.review_id.is_none() || shown == 1;
    let mut s = String::new();
    if intro {
        s.push_str(&format!(
            "This change was made by coding agents for the request below (run \"{}\").\n\n\
             Request:\n{}\n",
            run.title,
            run.request.trim()
        ));
        s.push_str(&goal_block(run));
        if !run.figured_out.is_empty() {
            s.push_str("\nContext:\n");
            for f in &run.figured_out {
                s.push_str(&format!("- {f}\n"));
            }
        }
        if !run.assumptions.is_empty() {
            s.push_str("\nAssumptions made instead of asking:\n");
            for a in &run.assumptions {
                s.push_str(&format!("- {a}\n"));
            }
        }
        if !run.tasks.is_empty() {
            s.push_str("\nPlan:\n");
            for t in &run.tasks {
                let who = t
                    .worker
                    .as_deref()
                    .and_then(|id| run.worker(id))
                    .map(|w| format!(" ({})", w.name))
                    .unwrap_or_default();
                s.push_str(&format!("- {}{who}\n", t.title));
                if !t.detail.trim().is_empty() {
                    s.push_str(&format!("  {}\n", t.detail.trim()));
                }
            }
        }
        s.push_str(&worker_notes(run, "\nWhat the workers say they did:\n"));
        if shown > 1 {
            s.push_str(&format!("\nThis is review round {shown}.\n"));
        }
        s.push_str(&overridden_findings(run));
        s.push_str(
            "\nReview the change against this intent. Rate a finding that breaks the goal or an \
             invariant as major or critical.\n",
        );
        s.push_str(REVIEW_RULES);
        return s;
    }
    s.push_str(&format!(
        "Round {shown}.\n\nRequest: {}\n",
        run.request.trim()
    ));
    s.push_str(&goal_block(run));
    let previous: Vec<&Finding> = run
        .findings
        .iter()
        .filter(|f| f.round + 1 == round && !f.overridden && !f.muted)
        .collect();
    if previous.is_empty() {
        s.push_str("\nThe previous round had no open findings.\n");
    } else {
        s.push_str("\nThe previous round's findings:\n");
        for f in previous {
            let mut line = finding_line(f);
            if let Some(w) = f.worker.as_deref().and_then(|id| run.worker(id)) {
                line.push_str(&format!(" (sent to {})", w.name));
            }
            if f.unresolved() {
                line.push_str(UNRESOLVED);
            }
            s.push_str(&line);
            s.push('\n');
        }
    }
    s.push_str(&worker_notes(run, "\nThe workers' latest notes:\n"));
    s.push_str(&overridden_findings(run));
    s.push_str(&format!(
        "\nReview the whole change against the request's goal, not only the fixes. {LATER_ROUND} \
         Rate a finding that breaks the goal or an invariant as major or critical.\n"
    ));
    s.push_str(REVIEW_RULES);
    s
}

/// Later-round guidance: what changed since the previous round is new code.
const LATER_ROUND: &str = "Workers fixed the blocking ones and may have applied the \
nits/advisory ones: review every change made since as new code. Flag any applied suggestion \
that trades correctness for efficiency or simplicity. Look for interactions between parts \
changed in different rounds (one part relying on another that has since changed).";

/// The run's invariants for reviewers, or a note to derive the goal from the request.
fn goal_block(run: &Run) -> String {
    if run.invariants.is_empty() {
        return "\nDerive the request's goal from the request; a finding that breaks it is \
                blocking.\n"
            .into();
    }
    let mut s = String::from("\nInvariants (a finding that breaks one is blocking):\n");
    for i in &run.invariants {
        s.push_str(&format!("- {i}\n"));
    }
    s
}

/// Each worker's latest note under `heading` (empty if no worker has one).
fn worker_notes(run: &Run, heading: &str) -> String {
    let notes: Vec<String> = run
        .workers
        .iter()
        .filter(|w| !w.note.trim().is_empty())
        .map(|w| format!("- {}: {}\n", w.name, w.note.trim()))
        .collect();
    if notes.is_empty() {
        String::new()
    } else {
        format!("{heading}{}", notes.concat())
    }
}

/// Findings the user overrode, so syna does not raise them again (empty if none).
fn overridden_findings(run: &Run) -> String {
    let over: Vec<&Finding> = run.findings.iter().filter(|f| f.overridden).collect();
    if over.is_empty() {
        return String::new();
    }
    let mut s = String::from("\nThe user overrode these; do not raise them again:\n");
    for f in over {
        s.push_str(&finding_line(f));
        s.push('\n');
    }
    s
}

/// Ask the orchestrator to merge the moved base branch into the run's branch (in its
/// worktree, where the run's work is already committed) so mimir can land it.
pub fn merge_base_in(run: &Run) -> String {
    let base = if run.base.trim().is_empty() {
        "main"
    } else {
        run.base.trim()
    };
    format!(
        "The user approved merging this run into `{base}`, but `{base}` has moved on since the \
         run started. mimir already committed the run's work on this worktree's branch. Merge \
         `{base}` into it here, in this worktree:\n\
         1. `git merge {base}` (use the local branch `{base}`, do not fetch).\n\
         2. If it conflicts, resolve every conflict by editing the files so both the run's \
         change and the new work on `{base}` are kept, then `git add` them and \
         `git commit --no-edit`. Do not use `--ours`/`--theirs` wholesale, and do not touch \
         any other checkout or branch.\n\
         3. Check the result: make sure it builds and run the relevant tests if that is quick.\n\
         4. Report `mimir report merge-ready \"<one line on what you resolved, if anything>\"`. \
         mimir then lands the branch on `{base}`.\n\
         If a conflict needs a decision only the user can make, or the merge cannot be done, \
         run `git merge --abort` and report `mimir report merge-failed \"<why>\"` instead."
    )
}

/// Ask the orchestrator for the PR title and body (or, for a local merge, the merge
/// commit message) at the gate.
pub fn pr_draft_request(run: &Run) -> String {
    let mut s = match run.target {
        Target::Pr => format!(
            "All work passed review. Write the PR description from the actual diff (it is not \
             committed: use `git diff` and `git status`), then send it with \
             `mimir report pr-draft --title \"<title>\" --body - <<'EOF' ... EOF`.\n\n\
             {PR_STYLE}\n"
        ),
        Target::LocalMerge if run.in_place => {
            let base = if run.base.trim().is_empty() {
                "the checked-out branch"
            } else {
                run.base.trim()
            };
            format!(
                "All work passed review. This run is committed directly on `{base}` in the \
                 project folder: there is no PR. Write the commit message from the actual diff \
                 (it is not committed: use `git diff` and `git status`): the title is the commit \
                 subject (one short line), the body is the commit body. Send it with \
                 `mimir report pr-draft --title \"<subject>\" --body - <<'EOF' ... EOF`.\n"
            )
        }
        Target::LocalMerge => {
            let base = if run.base.trim().is_empty() {
                "the base branch"
            } else {
                run.base.trim()
            };
            format!(
                "All work passed review. This run is merged into `{base}` locally: there is no \
                 PR. Write the merge commit message from the actual diff (it is not committed: \
                 use `git diff` and `git status`): the title is the commit subject (one short \
                 line), the body is the commit body. Send it with \
                 `mimir report pr-draft --title \"<subject>\" --body - <<'EOF' ... EOF`.\n"
            )
        }
    };
    if !run.assumptions.is_empty() {
        s.push_str("\nInclude an \"## Assumptions\" section with:\n");
        for a in &run.assumptions {
            s.push_str(&format!("- {a}\n"));
        }
    }
    // The current round's open findings, a repeat listed once as its original.
    let open: Vec<&Finding> = run.open_findings();
    if !open.is_empty() {
        s.push_str(
            "\nThese review findings were NOT resolved; list them under \"## Known issues\":\n",
        );
        for f in open {
            s.push_str(&finding_line(f));
            s.push('\n');
        }
    }
    s
}

/// A rework prompt typed again after a possibly failed delivery.
pub fn resent(text: &str) -> String {
    format!(
        "(Resent in case the earlier message was lost. If you already have it and are \
         working on it, carry on and report done once.)\n\n{text}"
    )
}

/// Suffix for a previous finding that repeats one already sent to its worker.
const UNRESOLVED: &str = " (unresolved, already sent to the worker)";

/// Ensure a PR body lists the run's assumptions (appends a section if missing).
pub fn body_with_assumptions(body: &str, assumptions: &[String]) -> String {
    if assumptions.is_empty() || body.to_ascii_lowercase().contains("assumptions") {
        return body.to_string();
    }
    let mut s = body.trim_end().to_string();
    if !s.is_empty() {
        s.push_str("\n\n");
    }
    s.push_str("## Assumptions\n");
    for a in assumptions {
        s.push_str(&format!("- {a}\n"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_review_scopes() {
        let p = session_review("main", false);
        assert!(p.contains("git merge-base main HEAD") && p.contains("Do NOT edit"));
        let p = session_review("main", true);
        assert!(!p.contains("merge-base") && p.contains("uncommitted"));
    }
    use crate::factory::{Task, WorkerStatus};

    #[test]
    fn system_prompts_mention_cli() {
        assert!(system_prompt(Role::Orchestrator).contains("mimir report plan --json -"));
        assert!(system_prompt(Role::Orchestrator).contains("Assumptions"));
        assert!(system_prompt(Role::Orchestrator).contains("Open with WHY"));
        assert!(system_prompt(Role::Orchestrator).contains("6. For a local merge"));
        assert!(system_prompt(Role::Orchestrator).contains("follow-up round"));
        assert!(system_prompt(Role::Orchestrator).contains("exits non-zero"));
        assert!(system_prompt(Role::Orchestrator).contains("targeted searches"));
        assert!(system_prompt(Role::Orchestrator).contains("file:line"));
        assert!(system_prompt(Role::Orchestrator).contains("One worker is the default"));
        assert!(system_prompt(Role::Worker).contains("trust it and read only what it"));
        assert!(system_prompt(Role::Worker).contains("mimir report done"));
        assert!(system_prompt(Role::Worker).contains("mimir report progress"));
        for p in [worker_findings(1, &[]), send_back("x")] {
            assert!(p.contains("mimir report progress") && p.contains("mimir report done"));
        }
        assert!(system_prompt(Role::Reviewer).contains("mimir report findings --json -"));
        assert!(system_prompt(Role::Reviewer).contains("mimir report approve"));
        assert!(
            system_prompt(Role::Reviewer).contains("breaks the request's goal or an invariant")
        );
        assert!(system_prompt(Role::Reviewer).contains("Verify claims instead of trusting them"));
        assert!(system_prompt(Role::Reviewer).contains("list the relevant states and transitions"));
        assert!(system_prompt(Role::Reviewer).contains("Attribute each finding"));
        assert!(system_prompt(Role::Orchestrator).contains("--invariant"));
    }

    #[test]
    fn goal_block_with_and_without_invariants() {
        let mut r = Run::new("id1234".into(), "p".into(), "do it".into());
        assert!(goal_block(&r).contains("Derive the request's goal from the request"));
        r.invariants.push("main never skips staging".into());
        let g = goal_block(&r);
        assert!(
            g.contains(
                "Invariants (a finding that breaks one is blocking):\n- main never skips staging"
            ),
            "{g}"
        );
        assert!(!g.contains("Derive"));
        let w = Worker {
            id: "w1".into(),
            name: "worker-1".into(),
            pane_id: "p1".into(),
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
            started_at: 0,
            finished_at: None,
            last_file: String::new(),
        };
        assert!(worker_initial(&r, &w).contains("Must hold:\n- main never skips staging"));
    }

    #[test]
    fn worker_findings_weigh_optional_suggestions() {
        use crate::factory::{Finding, Severity};
        let f = Finding {
            id: "f1".into(),
            severity: Severity::Nit,
            worker: None,
            file: None,
            line: None,
            text: "narrow the window".into(),
            round: 1,
            overridden: false,
            sent: false,
            repeat_of: None,
            level: None,
            muted: false,
        };
        let p = worker_findings(1, &[&f]);
        assert!(
            p.contains("apply one only if it keeps the change correct"),
            "{p}"
        );
        assert!(p.contains("trades correctness for efficiency"), "{p}");
        assert!(p.contains("[f1] nit: narrow the window"), "{p}");
    }

    #[test]
    fn reviewer_round_later_rounds_review_whole_change() {
        use crate::factory::{Finding, Severity};
        let mut r = Run::new("id1234".into(), "p".into(), "do it".into());
        r.review_round = 1;
        let p = reviewer_round(&r, "main", 3, false);
        assert!(
            p.contains("whole diff") && p.contains("Derive the request's goal"),
            "{p}"
        );
        assert!(!p.contains("Previous round"), "{p}");
        let finding = |id: &str, sev| Finding {
            id: id.into(),
            severity: sev,
            worker: None,
            file: None,
            line: None,
            text: format!("problem {id}"),
            round: 1,
            overridden: false,
            sent: false,
            repeat_of: None,
            level: None,
            muted: false,
        };
        r.findings = vec![
            finding("f1", Severity::Blocking),
            finding("f2", Severity::Nit),
        ];
        r.invariants.push("X holds".into());
        r.review_round = 2;
        r.findings[0].repeat_of = Some("f0".into());
        let p = reviewer_round(&r, "main", 3, false);
        assert!(
            p.contains("problem f1 (unresolved, already sent to the worker)"),
            "{p}"
        );
        assert!(!p.contains("problem f2 (unresolved"), "{p}");
        assert!(p.contains("Invariants (a finding that breaks one is blocking):\n- X holds"));
        assert!(p.contains("[f1] BLOCKING: problem f1"), "{p}");
        assert!(p.contains("[f2] nit: problem f2"), "{p}");
        assert!(
            p.contains("review every change made since as new code"),
            "{p}"
        );
        assert!(p.contains("changed in different rounds"), "{p}");
        assert!(p.contains("whole diff against the request's goal"), "{p}");
        // A full review only asks for the whole diff.
        let p = reviewer_round(&r, "main", 3, true);
        assert!(!p.contains("problem f2") && p.contains("whole diff"), "{p}");
    }

    #[test]
    fn linear_initial_prompt() {
        let r = Run::new("id1234".into(), "p".into(), "LIN-42".into());
        assert!(orchestrator_initial(&r).contains("Linear issue LIN-42"));
    }

    #[test]
    fn syna_instructions_first_and_later_rounds() {
        use crate::factory::{Finding, Severity};
        let mut r = Run::new("id1234".into(), "p".into(), "Add rate limiting".into());
        r.tasks.push(Task {
            id: "t1".into(),
            title: "limiter".into(),
            detail: "token bucket".into(),
            files: vec!["src/limit.rs".into()],
            worker: Some("w1".into()),
            status: TaskStatus::Done,
        });
        for i in 1..=2 {
            r.workers.push(Worker {
                id: format!("w{i}"),
                name: format!("worker-{i}"),
                pane_id: format!("p{i}"),
                task_ids: vec![],
                status: WorkerStatus::Done,
                progress: 100,
                note: format!("note {i}"),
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
        }
        r.review_round = 1;
        let p = syna_instructions(&r, false);
        assert!(p.contains("Request:\nAdd rate limiting"), "{p}");
        assert!(p.contains("- limiter (worker-1)\n  token bucket"), "{p}");
        assert!(p.contains("- worker-2: note 2"), "{p}");
        assert!(p.contains("against this intent"), "{p}");
        assert!(p.contains("as major or critical"), "{p}");
        assert!(p.contains("Verify claims instead of trusting them"), "{p}");
        assert!(p.contains("Derive the request's goal"), "{p}");

        // Round 2 of an existing review: the previous blocking findings and overrides.
        r.syna.review_id = Some("r-1".into());
        let finding = |id: &str, sev, overridden| Finding {
            id: id.into(),
            severity: sev,
            worker: Some("w2".into()),
            file: Some("src/a.rs".into()),
            line: Some(3),
            text: format!("A1 problem {id}"),
            round: 1,
            overridden,
            sent: false,
            repeat_of: None,
            level: None,
            muted: false,
        };
        r.findings = vec![
            finding("f1", Severity::Blocking, false),
            finding("f2", Severity::Nit, false),
            finding("f3", Severity::Blocking, true),
        ];
        r.review_round = 2;
        r.invariants.push("limits apply per user".into());
        let p = syna_instructions(&r, false);
        assert!(p.starts_with("Round 2."), "{p}");
        assert!(p.contains("Request: Add rate limiting"), "{p}");
        assert!(p.contains("- limits apply per user"), "{p}");
        assert!(
            p.contains("[f1] BLOCKING src/a.rs:3: A1 problem f1 (sent to worker-2)"),
            "{p}"
        );
        assert!(
            p.contains("[f2] nit src/a.rs:3: A1 problem f2 (sent to worker-2)"),
            "{p}"
        );
        assert!(!p.contains("problem f3 (sent"), "{p}");
        assert!(
            p.contains("review every change made since as new code"),
            "{p}"
        );
        assert!(
            p.contains("list the relevant states and transitions"),
            "{p}"
        );
        assert!(p.contains("- worker-1: note 1"), "{p}");
        assert!(
            p.contains("overrode these; do not raise them again:\n- [f3]"),
            "{p}"
        );
        assert!(!p.contains("Plan:"), "{p}");
        // A full review describes the intent again.
        let p = syna_instructions(&r, true);
        assert!(
            p.contains("Request:") && p.contains("review round 2"),
            "{p}"
        );
    }

    #[test]
    fn worker_prompt_lists_other_files() {
        let mut r = Run::new("id1234".into(), "p".into(), "do it".into());
        for (i, f) in ["a.rs", "b.rs"].iter().enumerate() {
            r.tasks.push(Task {
                id: format!("t{}", i + 1),
                title: format!("task {}", i + 1),
                detail: String::new(),
                files: vec![f.to_string()],
                worker: Some(format!("w{}", i + 1)),
                status: TaskStatus::Pending,
            });
            r.workers.push(Worker {
                id: format!("w{}", i + 1),
                name: format!("worker-{}", i + 1),
                pane_id: format!("p{i}"),
                task_ids: vec![format!("t{}", i + 1)],
                status: WorkerStatus::Starting,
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
        }
        let p = worker_initial(&r, &r.workers[0]);
        assert!(p.contains("task 1"));
        assert!(!p.contains("task 2"));
        assert!(p.contains("worker-2: b.rs"));
        assert!(!p.contains("follow-up round"));
        let p = worker_follow_up(&r, &r.workers[1]);
        assert!(p.contains("task 2") && !p.contains("task 1"));
        assert!(p.contains("follow-up round") && p.contains("worker-1: a.rs"));
        assert!(p.contains("mimir report progress") && p.contains("mimir report done"));
        let p = worker_reassigned(&r, &r.workers[1]);
        assert!(p.contains("mimir report progress") && p.contains("mimir report done"));

        // worker-1 finished task 1 and is handed task 3: only the open task is listed,
        // while the other workers' files still cover every task.
        r.tasks[0].status = TaskStatus::Done;
        r.tasks.push(Task {
            id: "t3".into(),
            title: "task 3".into(),
            detail: "do three".into(),
            files: vec!["c.rs".into()],
            worker: Some("w1".into()),
            status: TaskStatus::Pending,
        });
        r.workers[0].task_ids.push("t3".into());
        for p in [
            worker_follow_up(&r, &r.workers[0]),
            worker_reassigned(&r, &r.workers[0]),
        ] {
            assert!(p.contains("- task 3\n  do three\n  Files: c.rs"), "{p}");
            assert!(!p.contains("task 1") && p.contains("worker-2: b.rs"), "{p}");
            assert!(p.contains("mimir report done"));
        }
        let p = worker_reassigned(&r, &r.workers[0]);
        assert!(p.contains("new follow-up task") && p.contains("uncommitted"));
        // The initial prompt lists every task.
        assert!(worker_initial(&r, &r.workers[0]).contains("task 1"));
        let p = worker_follow_up(&r, &r.workers[1]);
        assert!(p.contains("worker-1: a.rs, c.rs"));
    }

    #[test]
    fn assumptions_appended_once() {
        let a = vec!["X is fine".to_string()];
        assert!(body_with_assumptions("Body", &a).contains("## Assumptions\n- X is fine"));
        assert_eq!(
            body_with_assumptions("## Assumptions\n- y", &a),
            "## Assumptions\n- y"
        );
        assert_eq!(body_with_assumptions("Body", &[]), "Body");
    }

    #[test]
    fn pr_draft_request_per_target() {
        let mut r = Run::new("id1234".into(), "p".into(), "do it".into());
        r.base = "main".into();
        let pr = pr_draft_request(&r);
        assert!(pr.contains("PR description"));
        assert!(pr.contains("## Why"));
        assert!(pr.contains("Open with WHY"));
        r.target = Target::LocalMerge;
        let m = pr_draft_request(&r);
        assert!(!m.contains("## Why"));
        assert!(m.contains("merge commit message"));
        assert!(m.contains("merged into `main` locally"));
        assert!(m.contains("mimir report pr-draft"));
        r.assumptions.push("X".into());
        assert!(pr_draft_request(&r).contains("section with:\n- X"));
    }

    #[test]
    fn in_place_prompts_mention_project_folder() {
        let mut r = Run::new("id1234".into(), "p".into(), "do it".into());
        r.base = "main".into();
        assert!(!orchestrator_initial(&r).contains("project folder"));
        r.in_place = true;
        r.target = Target::LocalMerge;
        assert!(
            orchestrator_initial(&r).contains("directly in the project folder on branch `main`")
        );
        assert!(reviewer_round(&r, "main", 3, true).contains("leave them alone"));
        assert!(pr_draft_request(&r).contains("committed directly on `main`"));
    }
}
