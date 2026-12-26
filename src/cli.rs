//! CLI commands: `mimir new`, `mimir runs`, `mimir report`, `mimir hub` and `mimir usage`.

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mimir_core::config::{Config, Paths, expand_tilde};
use mimir_core::factory::{
    FINDING_LEVELS, PlannedTask, Report, ReportFinding, ReportQuestion, Run, RunReviewer, Severity,
    Target, effort_alias, model_alias,
};
use mimir_core::hub::{HubCmd, HubThread, ThreadState};
use mimir_core::model::{AppState, Id, now_secs};
use mimir_core::protocol::{ClientMsg, ServerMsg, decode, encode};
use mimir_core::usage::{AgentUsage, TokenStats, fmt_reset, fmt_tokens};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Creating a worktree of a big repository can take a while.
const WORKTREE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Send messages on one connection and collect replies until `done` says stop.
fn exchange(msgs: &[ClientMsg], done: impl FnMut(&ServerMsg) -> bool) -> Result<Vec<ServerMsg>> {
    exchange_within(REPLY_TIMEOUT, msgs, done)
}

/// `exchange`, waiting at most `timeout` for each reply.
fn exchange_within(
    timeout: Duration,
    msgs: &[ClientMsg],
    mut done: impl FnMut(&ServerMsg) -> bool,
) -> Result<Vec<ServerMsg>> {
    let sock = Paths::socket();
    let mut s = UnixStream::connect(&sock).with_context(|| {
        format!(
            "the mimir daemon is not running (socket {})",
            sock.display()
        )
    })?;
    for m in msgs {
        s.write_all(&encode(m))?;
    }
    s.flush()?;
    s.set_read_timeout(Some(timeout))?;
    let mut rd = BufReader::new(s);
    let mut out = vec![];
    let mut line = String::new();
    loop {
        line.clear();
        match rd.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) if line.trim().is_empty() => {}
            Ok(_) => {
                let m: ServerMsg = decode(&line)?;
                let stop = done(&m);
                out.push(m);
                if stop {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                bail!("no reply from the mimir daemon")
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(out)
}

fn state_of(msgs: Vec<ServerMsg>) -> Result<AppState> {
    let mut errors = vec![];
    for m in msgs {
        match m {
            ServerMsg::State(s) => return Ok(s),
            ServerMsg::Error(e) => errors.push(e),
            _ => {}
        }
    }
    if errors.is_empty() {
        bail!("the daemon sent no state")
    } else {
        bail!(errors.join("; "))
    }
}

fn query() -> Result<AppState> {
    state_of(exchange(&[ClientMsg::Query], |m| {
        matches!(m, ServerMsg::State(_))
    })?)
}

fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn find_by_path(state: &AppState, path: &Path) -> Option<Id> {
    state
        .projects
        .iter()
        .find(|p| canonical(&p.path) == path)
        .map(|p| p.id.clone())
}

/// The project for `project` (a name, id or directory), else the git repository containing
/// `dir`. Adds the repository to mimir when it is not a project yet.
fn resolve_project(state: &AppState, project: Option<&str>, dir: &Path) -> Result<Id> {
    let by_name = project.and_then(|p| {
        state
            .projects
            .iter()
            .find(|x| x.name.eq_ignore_ascii_case(p) || x.id == p)
            .map(|x| x.id.clone())
    });
    if let Some(id) = by_name {
        return Ok(id);
    }
    let dir = match project {
        Some(p) => {
            let d = expand_tilde(p);
            if !d.is_dir() {
                bail!("unknown project '{p}' (neither a project name nor a directory)");
            }
            d
        }
        None => dir.to_path_buf(),
    };
    let root = git_toplevel(&dir).with_context(|| {
        format!(
            "{} is not inside a git repository; pass -p <project name or path>",
            dir.display()
        )
    })?;
    let path = canonical(&root);
    if let Some(id) = find_by_path(state, &path) {
        return Ok(id);
    }
    let msgs = exchange(
        &[
            ClientMsg::AddProject {
                path: path.clone(),
                name: None,
                default_agent: None,
            },
            ClientMsg::Query,
        ],
        |m| matches!(m, ServerMsg::State(_)),
    )?;
    let state = state_of(msgs)?;
    let id = find_by_path(&state, &path)
        .with_context(|| format!("could not add project {}", path.display()))?;
    eprintln!("mimir: added project {}", path.display());
    Ok(id)
}

fn new_run_msg(
    project_id: String,
    request: String,
    target: Target,
    skip_review: bool,
    in_place: bool,
    reviewer: RunReviewer,
    approve_findings: bool,
) -> ClientMsg {
    ClientMsg::NewRun {
        project_id,
        request,
        target,
        skip_review,
        in_place,
        reviewer,
        approve_findings,
    }
}

/// `mimir new "<request>" [options]`: queue a run and print its short id.
pub fn new_run(
    request: String,
    project: Option<String>,
    target: Target,
    skip_review: bool,
    in_place: bool,
    reviewer: Option<RunReviewer>,
    approve_findings: bool,
) -> Result<()> {
    if request.trim().is_empty() {
        bail!("empty request");
    }
    let state = query()?;
    let project_id = resolve_project(&state, project.as_deref(), &std::env::current_dir()?)?;
    let msgs = exchange(
        &[new_run_msg(
            project_id,
            request,
            target,
            skip_review,
            in_place,
            reviewer.unwrap_or_else(|| Config::load().factory.reviewer),
            approve_findings || Config::load().factory.approve_findings,
        )],
        |m| matches!(m, ServerMsg::FocusRun { .. } | ServerMsg::Error(_)),
    )?;
    for m in msgs {
        match m {
            ServerMsg::FocusRun { run_id } => {
                println!("r-{}", &run_id[..run_id.len().min(4)]);
                return Ok(());
            }
            ServerMsg::Error(e) => bail!(e),
            _ => {}
        }
    }
    bail!("the daemon did not confirm the run")
}

fn fmt_age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d", s / 86400),
    }
}

/// Render the `mimir runs` table.
pub fn runs_table(state: &AppState, max_rounds: u8, now: u64) -> String {
    let mut rows = vec![[
        "ID".to_string(),
        "STAGE".into(),
        "STATUS".into(),
        "ROUND".into(),
        "WORKERS".into(),
        "AGE".into(),
        "PROJECT".into(),
        "TITLE".into(),
    ]];
    let mut runs: Vec<&Run> = state.runs.iter().collect();
    runs.sort_by_key(|r| r.created_at);
    for r in runs {
        let project = state
            .project(&r.project_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "?".into());
        let mut round = match (r.review_round, r.skip_review) {
            (0, true) => "skip".into(),
            (0, false) => "-".into(),
            (n, true) => format!("{n}/{max_rounds} off"),
            (n, false) => format!("{n}/{max_rounds}"),
        };
        if r.reviewer != RunReviewer::Builtin && !r.skip_review {
            round = format!("{round} {}", r.reviewer.label());
        }
        let workers = if r.workers.is_empty() {
            "-".into()
        } else {
            format!("{}/{}", r.active_workers(), r.workers.len())
        };
        rows.push([
            r.short_id(),
            r.stage.label().to_string(),
            if r.archived { "archived" } else { r.label() }.to_string(),
            round,
            workers,
            fmt_age(r.elapsed(now)),
            project,
            r.title.clone(),
        ]);
    }
    let widths: Vec<usize> = (0..8)
        .map(|i| {
            rows.iter()
                .map(|row| row[i].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in &rows {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i == 7 {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<w$}  ", w = widths[i]));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// `mimir runs`.
pub fn runs() -> Result<()> {
    let state = query()?;
    if state.runs.is_empty() {
        println!("no runs (start one with `mimir new \"<request>\"`)");
        return Ok(());
    }
    let max = Config::load().factory.max_review_rounds;
    print!("{}", runs_table(&state, max, now_secs()));
    Ok(())
}

// ---- mimir usage ----

/// Text bar of `width` cells for a 0..=100 percentage.
fn usage_bar(percent: f64, width: usize) -> String {
    let filled = ((percent.clamp(0.0, 100.0) / 100.0) * width as f64).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

/// Render the `mimir usage` text output.
pub fn usage_text(usage: &[AgentUsage], now: u64) -> String {
    let mut out = String::new();
    for (i, u) in usage.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match &u.plan {
            Some(p) => out.push_str(&format!("{} ({p})\n", u.agent)),
            None => out.push_str(&format!("{}\n", u.agent)),
        }
        let width = u
            .windows
            .iter()
            .map(|w| w.label.chars().count())
            .max()
            .unwrap_or(0);
        for w in &u.windows {
            let reset = w
                .resets_at
                .map(|t| format!("  resets {}", fmt_reset(t, now)))
                .unwrap_or_default();
            out.push_str(&format!(
                "  {:<width$}  {}  {:>3.0}%{reset}\n",
                w.label,
                usage_bar(w.percent, 20),
                w.percent,
            ));
        }
        if u.windows.is_empty() && u.error.is_none() {
            out.push_str("  no usage data yet\n");
        }
        if let Some(e) = &u.error {
            out.push_str(&format!("  error: {e}\n"));
        }
        if u.fetched_at > 0 && (u.error.is_some() || now.saturating_sub(u.fetched_at) >= 60) {
            out.push_str(&format!(
                "  updated {} ago\n",
                fmt_age(now.saturating_sub(u.fetched_at))
            ));
        }
    }
    out
}

/// `mimir usage [--json]`: ask the daemon to refresh, wait briefly for it, then print.
pub fn usage(json: bool) -> Result<()> {
    let before = query()?.usage;
    let mut usage = state_of(exchange(
        &[ClientMsg::RefreshUsage, ClientMsg::Query],
        |m| matches!(m, ServerMsg::State(_)),
    )?)?
    .usage;
    // The fetch runs in the background (curl, up to a few seconds); poll until it lands.
    // Skip the wait when everything is fresh: the daemon ignores refreshes within 30s.
    let now = now_secs();
    let fresh = !usage.is_empty() && usage.iter().all(|u| now.saturating_sub(u.fetched_at) < 30);
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while !fresh && usage == before && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        usage = query()?.usage;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&usage)?);
    } else if usage.is_empty() {
        println!("no usage data yet (the daemon is still fetching; try again in a moment)");
    } else {
        print!("{}", usage_text(&usage, now_secs()));
    }
    Ok(())
}

/// Render the `mimir stats` text output.
pub fn stats_text(s: &TokenStats) -> String {
    let mut out = String::new();
    for w in &s.windows {
        let t = &w.totals;
        let opt = |v: Option<u64>| v.map(fmt_tokens).unwrap_or_else(|| "–".into());
        let cache = t
            .cache_hit_pct()
            .map(|p| format!("{p:.0}%"))
            .unwrap_or_else(|| "–".into());
        out.push_str(&format!(
            "last {} days: {} tokens in {} turns, {} sessions\n",
            w.days,
            fmt_tokens(t.total()),
            t.turns,
            w.sessions
        ));
        out.push_str(&format!(
            "  context per turn {}  first turn {}  output {}  cache hits {cache}\n",
            opt(w.context_per_turn()),
            opt(w.first_turn_avg()),
            fmt_tokens(t.output)
        ));
        let mut models: Vec<_> = t.models.iter().collect();
        models.sort_by_key(|a| std::cmp::Reverse(a.1.total()));
        out.push_str("  models:\n");
        for (m, mt) in models {
            let share = if t.turns > 0 {
                mt.turns as f64 * 100.0 / t.turns as f64
            } else {
                0.0
            };
            out.push_str(&format!(
                "    {:<22} {:>8}  {:>6} turns ({share:.0}%)\n",
                m.strip_prefix("claude-").unwrap_or(m),
                fmt_tokens(mt.total()),
                mt.turns
            ));
        }
        out.push_str("  projects:\n");
        for p in &w.projects {
            out.push_str(&format!(
                "    {:<22} {:>8}  {:>6} turns\n",
                p.name,
                fmt_tokens(p.tokens.total()),
                p.tokens.turns
            ));
        }
        out.push('\n');
    }
    out
}

/// `mimir stats [--json]`: token usage of all Claude sessions, as the daemon last scanned it.
pub fn stats(json: bool) -> Result<()> {
    let mut st = query()?.token_stats;
    // A freshly started daemon scans in the background; wait a moment for it.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while st.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(300));
        st = query()?.token_stats;
    }
    match st {
        Some(s) if json => println!("{}", serde_json::to_string_pretty(&s)?),
        Some(s) => print!("{}", stats_text(&s)),
        None => {
            println!("no token stats yet (the daemon is still scanning; try again in a moment)")
        }
    }
    Ok(())
}

// ---- mimir report ----

#[derive(Subcommand, Debug)]
pub enum ReportCmd {
    /// Orchestrator: what you figured out.
    /// `--json -`: {"title": "...", "figured_out": ["..."], "invariants": ["..."]}
    Context {
        #[arg(long)]
        title: Option<String>,
        /// What must always hold for the request to be met (repeatable).
        #[arg(long = "invariant")]
        invariants: Vec<String>,
        /// JSON from stdin (`-`), a file, or inline.
        #[arg(long)]
        json: Option<String>,
        /// Facts, one per argument.
        facts: Vec<String>,
    },
    /// Orchestrator: questions for the user. `--json -`: [{"text": "...", "options": ["a", "b"]}]
    Ask {
        #[arg(long)]
        json: Option<String>,
        /// Questions without options, one per argument.
        questions: Vec<String>,
    },
    /// Orchestrator: the task split. `--json -`: [{"title", "detail", "files": [...], "worker": 1, "model": "sonnet", "effort": "medium"}]
    Plan {
        #[arg(long)]
        json: String,
    },
    /// Orchestrator: PR title and body. `--body -` reads the body from stdin.
    PrDraft {
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        /// {"title": "...", "body": "..."}
        #[arg(long)]
        json: Option<String>,
    },
    /// Worker: progress 0-100 and a short note.
    Progress { pct: String, note: Vec<String> },
    /// Worker: your task is done.
    Done { summary: Vec<String> },
    /// Reviewer: findings. `--json -`: [{"severity": "blocking|nit", "worker", "file", "line", "text"}]
    Findings {
        #[arg(long)]
        json: String,
    },
    /// Reviewer: no blocking findings.
    Approve { note: Vec<String> },
    /// Orchestrator: the base branch is merged into the run's branch; mimir can land it.
    MergeReady { note: Vec<String> },
    /// Orchestrator: the base branch could not be merged in (needs the user).
    MergeFailed { reason: Vec<String> },
    /// Any role: a line for the run's activity log.
    Log { text: Vec<String> },
}

/// Read a `--json`/`--body` argument: `-` = stdin, inline JSON, or a file path.
fn read_arg(spec: &str, json: bool) -> Result<String> {
    if spec == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        return Ok(s);
    }
    let t = spec.trim_start();
    if !json || t.starts_with('[') || t.starts_with('{') {
        return Ok(spec.to_string());
    }
    std::fs::read_to_string(spec).with_context(|| format!("reading {spec}"))
}

fn parse_json(spec: &str) -> Result<Value> {
    let text = read_arg(spec, true)?;
    serde_json::from_str(&text).context("invalid JSON")
}

/// The list in `v`: `v` itself if it's an array, else the first of `keys` holding one.
fn list<'a>(v: &'a Value, keys: &[&str]) -> Result<&'a Vec<Value>> {
    if let Some(a) = v.as_array() {
        return Ok(a);
    }
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_array))
        .with_context(|| {
            format!(
                "expected a JSON array (or an object with {})",
                keys.join("/")
            )
        })
}

fn str_of(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| match v.get(*k) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}

fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => vec![],
    }
}

fn digits(s: &str) -> Option<u32> {
    let d: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    d.parse().ok()
}

pub fn parse_tasks(v: &Value) -> Result<Vec<PlannedTask>> {
    list(v, &["tasks", "plan"])?
        .iter()
        .map(|t| {
            let title = str_of(t, &["title", "name"]).context("every task needs a title")?;
            Ok(PlannedTask {
                title,
                detail: str_of(t, &["detail", "description", "details"]).unwrap_or_default(),
                files: strings(t.get("files")),
                worker: str_of(t, &["worker"])
                    .and_then(|w| digits(&w))
                    .and_then(|n| u8::try_from(n).ok()),
                model: str_of(t, &["model"])
                    .and_then(|m| model_alias(&m))
                    .map(str::to_string),
                effort: str_of(t, &["effort"])
                    .and_then(|e| effort_alias(&e))
                    .map(str::to_string),
            })
        })
        .collect()
}

pub fn parse_findings(v: &Value) -> Result<Vec<ReportFinding>> {
    list(v, &["items", "findings"])?
        .iter()
        .map(|f| {
            let text = str_of(f, &["text", "message", "description", "body"])
                .context("every finding needs a text")?;
            let sev = str_of(f, &["severity", "level"])
                .unwrap_or_default()
                .to_ascii_lowercase();
            let severity = if [
                "blocking", "blocker", "block", "must", "major", "critical", "high", "error",
            ]
            .contains(&sev.as_str())
            {
                Severity::Blocking
            } else {
                Severity::Nit
            };
            let level = str_of(f, &["level", "severity"])
                .map(|l| l.trim().to_ascii_lowercase())
                .filter(|l| FINDING_LEVELS.contains(&l.as_str()));
            Ok(ReportFinding {
                severity,
                worker: str_of(f, &["worker"]),
                file: str_of(f, &["file", "path"]),
                line: str_of(f, &["line"]).and_then(|l| digits(&l)),
                text,
                level,
            })
        })
        .collect()
}

pub fn parse_questions(v: &Value) -> Result<Vec<ReportQuestion>> {
    list(v, &["questions"])?
        .iter()
        .map(|q| match q {
            Value::String(s) => Ok(ReportQuestion {
                text: s.clone(),
                options: vec![],
            }),
            _ => Ok(ReportQuestion {
                text: str_of(q, &["text", "question"]).context("every question needs a text")?,
                options: strings(q.get("options")),
            }),
        })
        .collect()
}

fn joined(words: Vec<String>) -> String {
    words.join(" ").trim().to_string()
}

/// Turn the CLI arguments into a `Report`.
pub fn build_report(cmd: ReportCmd) -> Result<Report> {
    Ok(match cmd {
        ReportCmd::Context {
            title,
            invariants,
            json,
            facts,
        } => {
            let (mut t, mut figured, mut inv) = (title, facts, invariants);
            if let Some(spec) = json {
                let v = parse_json(&spec)?;
                if v.is_array() {
                    figured.extend(strings(Some(&v)));
                } else {
                    t = t.or_else(|| str_of(&v, &["title"]));
                    figured.extend(strings(v.get("figured_out").or_else(|| v.get("facts"))));
                    inv.extend(strings(v.get("invariants")));
                }
            }
            Report::Context {
                title: t,
                figured_out: figured,
                invariants: inv,
            }
        }
        ReportCmd::Ask { json, questions } => {
            let mut qs: Vec<ReportQuestion> = questions
                .into_iter()
                .map(|text| ReportQuestion {
                    text,
                    options: vec![],
                })
                .collect();
            if let Some(spec) = json {
                qs.extend(parse_questions(&parse_json(&spec)?)?);
            }
            if qs.is_empty() {
                bail!("no questions given");
            }
            Report::Ask { questions: qs }
        }
        ReportCmd::Plan { json } => {
            let tasks = parse_tasks(&parse_json(&json)?)?;
            if tasks.is_empty() {
                bail!("the plan has no tasks");
            }
            Report::Plan { tasks }
        }
        ReportCmd::PrDraft { title, body, json } => {
            let (mut t, mut b) = (title, body.map(|b| read_arg(&b, false)).transpose()?);
            if let Some(spec) = json {
                let v = parse_json(&spec)?;
                t = t.or_else(|| str_of(&v, &["title"]));
                b = b.or_else(|| str_of(&v, &["body"]));
            }
            let title = t
                .filter(|t| !t.trim().is_empty())
                .context("--title is required")?;
            Report::PrDraft {
                title,
                body: b.unwrap_or_default(),
            }
        }
        ReportCmd::Progress { pct, note } => {
            let pct = digits(&pct)
                .context("progress needs a percentage 0-100")?
                .min(100) as u8;
            Report::Progress {
                pct,
                note: joined(note),
            }
        }
        ReportCmd::Done { summary } => Report::Done {
            summary: joined(summary),
        },
        ReportCmd::Findings { json } => Report::Findings {
            items: parse_findings(&parse_json(&json)?)?,
        },
        ReportCmd::Approve { note } => {
            let n = joined(note);
            Report::Approve {
                note: (!n.is_empty()).then_some(n),
            }
        }
        ReportCmd::MergeReady { note } => {
            let n = joined(note);
            Report::MergeReady {
                note: (!n.is_empty()).then_some(n),
            }
        }
        ReportCmd::MergeFailed { reason } => {
            let r = joined(reason);
            if r.is_empty() {
                bail!("say why the merge failed");
            }
            Report::MergeFailed { reason: r }
        }
        ReportCmd::Log { text } => {
            let t = joined(text);
            if t.is_empty() {
                bail!("empty log line");
            }
            Report::Log { text: t }
        }
    })
}

/// `mimir report <kind> …`: one-shot report from an agent pane.
pub fn report(cmd: ReportCmd) -> Result<()> {
    let pane_id = std::env::var("MIMIR_PANE_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .context(
            "MIMIR_PANE_ID is not set: `mimir report` only works inside a mimir factory pane",
        )?;
    let report = build_report(cmd)?;
    let msgs = exchange(&[ClientMsg::Report { pane_id, report }], |m| {
        matches!(m, ServerMsg::Notice(_) | ServerMsg::Error(_))
    })?;
    for m in msgs {
        match m {
            ServerMsg::Error(e) => bail!(e),
            ServerMsg::Notice(msg) => {
                if msg.is_empty() || msg == "ok" {
                    println!("mimir: reported");
                } else {
                    println!("mimir: {msg}");
                }
                return Ok(());
            }
            _ => {}
        }
    }
    bail!("the daemon did not confirm the report")
}

/// What Claude Code records about a running session in `<config>/sessions/<pid>.json`.
#[derive(Debug, PartialEq)]
pub struct ClaudeSessionFile {
    pub session_id: String,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
}

fn parse_session_file(text: &str) -> Option<ClaudeSessionFile> {
    let v: Value = serde_json::from_str(text).ok()?;
    let nonempty = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Some(ClaudeSessionFile {
        session_id: nonempty("sessionId")?,
        cwd: nonempty("cwd").map(PathBuf::from),
        name: nonempty("name"),
    })
}

fn read_session_file(sessions_dir: &Path, pid: u32) -> Option<ClaudeSessionFile> {
    parse_session_file(&std::fs::read_to_string(sessions_dir.join(format!("{pid}.json"))).ok()?)
}

/// Where the session runs and what to call it: the launch cwd and name from Claude's session
/// file when it names this session (the Bash tool's cwd may have drifted), else `cwd`
/// and the cwd's last path component.
fn adopt_target(
    file: Option<&ClaudeSessionFile>,
    session_id: &str,
    cwd: Option<PathBuf>,
    title: Option<String>,
    current_dir: &Path,
) -> (PathBuf, String) {
    let file = file.filter(|f| f.session_id == session_id);
    let cwd = cwd
        .or_else(|| file.and_then(|f| f.cwd.clone()))
        .unwrap_or_else(|| current_dir.to_path_buf());
    let title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .or_else(|| file.and_then(|f| f.name.clone()))
        .or_else(|| cwd.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "claude".into());
    (cwd, title)
}

fn adopt_msg(
    project_id: Id,
    cwd: PathBuf,
    session_id: String,
    pid: Option<u32>,
    title: String,
) -> ClientMsg {
    ClientMsg::AdoptSession {
        project_id,
        cwd,
        agent: "claude".into(),
        agent_session_id: session_id,
        pid,
        title,
    }
}

/// `mimir adopt`: hand the Claude Code session this runs in over to mimir.
pub fn adopt(
    session: Option<String>,
    cwd: Option<PathBuf>,
    title: Option<String>,
    no_kill: bool,
) -> Result<()> {
    if std::env::var_os("MIMIR_PANE_ID").is_some() {
        bail!("this is already a mimir pane; there is nothing to hand over");
    }
    let session_id = session
        .or_else(|| std::env::var("CLAUDE_CODE_SESSION_ID").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .context("no Claude Code session: run this from Claude Code or pass --session <id>")?;
    let pid = if no_kill {
        None
    } else {
        std::env::var("CLAUDE_PID")
            .ok()
            .and_then(|p| p.trim().parse::<u32>().ok())
    };
    let file = pid
        .zip(mimir_daemon::agents::claude_config_dir())
        .and_then(|(pid, dir)| read_session_file(&dir.join("sessions"), pid));
    let (cwd, title) = adopt_target(
        file.as_ref(),
        &session_id,
        cwd,
        title,
        &std::env::current_dir()?,
    );
    let state = query()?;
    let project_id = resolve_project(&state, None, &cwd)?;
    let msg = adopt_msg(project_id, cwd, session_id, pid, title.clone());
    let msgs = exchange(&[msg], |m| {
        matches!(m, ServerMsg::Notice(_) | ServerMsg::Error(_))
    })?;
    for m in msgs {
        match m {
            ServerMsg::Error(e) => bail!(e),
            ServerMsg::Notice(_) if pid.is_some() => {
                println!(
                    "mimir: session handed over; this Claude Code will exit in ~2s and resume in mimir as \"{title}\"."
                );
                return Ok(());
            }
            ServerMsg::Notice(_) => {
                println!("mimir: session handed over; resuming in mimir as \"{title}\".");
                return Ok(());
            }
            _ => {}
        }
    }
    bail!("the daemon did not confirm the handover")
}

#[derive(Subcommand)]
pub enum HubCliCmd {
    /// Orchestrator: start a child agent on a task (words, or `-`/nothing to read stdin).
    Spawn {
        /// Short name shown in mimir and used by the other commands.
        #[arg(long)]
        name: String,
        /// Give it its own git worktree and branch instead of the hub's folder.
        #[arg(long)]
        worktree: bool,
        #[arg(long, value_name = "haiku|sonnet|opus")]
        model: Option<String>,
        #[arg(long, value_name = "low|medium|high|max")]
        effort: Option<String>,
        task: Vec<String>,
    },
    /// Orchestrator: message a child (words, or `-`/nothing to read stdin).
    Send {
        /// The child's name or id.
        child: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
    /// Orchestrator: stop a child and close its terminal. Its worktree and files stay.
    Close { child: String },
    /// List the open children.
    List,
    /// Orchestrator: update the overview the user sees.
    Status {
        /// `-` (stdin), inline JSON or a file: {"summary": "...", "threads": [{"text": "...", "state": "open|waiting|done"}]}. A missing key keeps its old value.
        #[arg(long)]
        json: Option<String>,
        #[arg(long)]
        summary: Option<String>,
    },
    /// Child: report the task's result (words, or `-`/nothing to read stdin).
    Done {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        result: Vec<String>,
    },
    /// Add a line to the hub's activity log.
    Log {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
    },
}

pub fn parse_threads(v: &Value) -> Result<Vec<HubThread>> {
    v.as_array()
        .context("`threads` must be a list")?
        .iter()
        .map(|t| {
            if let Value::String(s) = t {
                return Ok(HubThread {
                    text: s.clone(),
                    state: ThreadState::Open,
                });
            }
            let state = match str_of(t, &["state", "status"]) {
                None => ThreadState::Open,
                Some(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "open" => ThreadState::Open,
                    "waiting" => ThreadState::Waiting,
                    "done" => ThreadState::Done,
                    _ => bail!("unknown thread state '{s}' (open, waiting or done)"),
                },
            };
            Ok(HubThread {
                text: str_of(t, &["text", "title"]).context("every thread needs a text")?,
                state,
            })
        })
        .collect()
}

/// Turn the CLI arguments into a `HubCmd`.
pub fn build_hub_cmd(cmd: HubCliCmd, mut stdin: impl Read) -> Result<HubCmd> {
    Ok(match cmd {
        HubCliCmd::Spawn {
            name,
            worktree,
            model,
            effort,
            task,
        } => HubCmd::Spawn {
            name,
            task: words_or_stdin(task, stdin, "task")?,
            worktree,
            model,
            effort,
        },
        HubCliCmd::Send { child, text } => HubCmd::Send {
            child,
            text: words_or_stdin(text, stdin, "message")?,
        },
        HubCliCmd::Close { child } => HubCmd::Close { child },
        HubCliCmd::List => HubCmd::List,
        HubCliCmd::Status { json, summary } => {
            let (mut summary, mut threads) = (summary, None);
            if let Some(spec) = json {
                // Not `parse_json`: the caller holds the stdin lock.
                let v: Value = if spec == "-" {
                    serde_json::from_reader(&mut stdin).context("invalid JSON")?
                } else {
                    parse_json(&spec)?
                };
                if !v.is_object() {
                    bail!("expected a JSON object with `summary` and/or `threads`");
                }
                summary = summary
                    .or_else(|| v.get("summary").and_then(Value::as_str).map(str::to_string));
                threads = v
                    .get("threads")
                    .filter(|t| !t.is_null())
                    .map(parse_threads)
                    .transpose()?;
            }
            if summary.is_none() && threads.is_none() {
                bail!("nothing to update: give a summary or threads");
            }
            HubCmd::Status { summary, threads }
        }
        HubCliCmd::Done { result } => HubCmd::Done {
            result: words_or_stdin(result, stdin, "result")?,
        },
        HubCliCmd::Log { text } => {
            let text = joined(text);
            if text.is_empty() {
                bail!("empty log line");
            }
            HubCmd::Log { text }
        }
    })
}

/// `mimir hub <command>`: one-shot command from a hub's orchestrator or child.
pub fn hub(cmd: HubCliCmd) -> Result<()> {
    let pane_id = std::env::var("MIMIR_PANE_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .context("MIMIR_PANE_ID is not set: `mimir hub` only works inside a hub's agent pane")?;
    let cmd = build_hub_cmd(cmd, std::io::stdin().lock())?;
    let timeout = match cmd {
        HubCmd::Spawn { worktree: true, .. } => WORKTREE_TIMEOUT,
        _ => REPLY_TIMEOUT,
    };
    let is_list = cmd == HubCmd::List;
    let msgs = exchange_within(timeout, &[ClientMsg::Hub { pane_id, cmd }], |m| {
        matches!(m, ServerMsg::Notice(_) | ServerMsg::Error(_))
    })?;
    for m in msgs {
        match m {
            ServerMsg::Error(e) => bail!(e),
            ServerMsg::Notice(msg) if is_list => {
                println!("{msg}");
                return Ok(());
            }
            ServerMsg::Notice(msg) => {
                println!("mimir: {msg}");
                return Ok(());
            }
            _ => {}
        }
    }
    bail!("the daemon did not confirm the command")
}

/// The joined words, or all of stdin when there are none or just `-`. `what` names it in
/// errors.
fn words_or_stdin(words: Vec<String>, mut stdin: impl Read, what: &str) -> Result<String> {
    let text = if words.is_empty() || words == ["-"] {
        let mut buf = String::new();
        stdin
            .read_to_string(&mut buf)
            .with_context(|| format!("reading the {what} from stdin"))?;
        buf
    } else {
        words.join(" ")
    };
    let text = text.trim().to_string();
    if text.is_empty() {
        bail!("empty {what}");
    }
    Ok(text)
}

/// Build the `SendToRun` message of `mimir send`: the text is the joined words, or all of
/// stdin when there are none or just `-`.
fn send_msg(
    run: String,
    text: Vec<String>,
    stdin: impl Read,
    mut from: Option<String>,
) -> Result<ClientMsg> {
    // Everything after the first word of the text is text, so `--from NAME` written last
    // lands in it: take it out again.
    let mut text = text;
    if from.is_none() {
        if let [.., flag, name] = text.as_slice()
            && flag == "--from"
        {
            from = Some(name.clone());
            text.truncate(text.len() - 2);
        } else if let Some(name) = text.last().and_then(|t| t.strip_prefix("--from=")) {
            from = Some(name.to_string());
            text.pop();
        }
    }
    let text = words_or_stdin(text, stdin, "message")?;
    let from = from
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| "external".into());
    Ok(ClientMsg::SendToRun {
        run_id: run,
        from,
        text,
    })
}

/// `mimir send <run> <text|->`: message a run's orchestrator from outside the run.
pub fn send(run: String, text: Vec<String>, from: Option<String>) -> Result<()> {
    let msg = send_msg(run, text, std::io::stdin().lock(), from)?;
    let msgs = exchange(&[msg], |m| {
        matches!(m, ServerMsg::Notice(_) | ServerMsg::Error(_))
    })?;
    for m in msgs {
        match m {
            ServerMsg::Error(e) => bail!(e),
            ServerMsg::Notice(msg) => {
                println!("mimir: {msg}");
                return Ok(());
            }
            _ => {}
        }
    }
    bail!("the daemon did not confirm the message")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sent(text: &[&str], stdin: &str, from: Option<&str>) -> Result<(String, String)> {
        let text = text.iter().map(|s| s.to_string()).collect();
        match send_msg("r-1".into(), text, stdin.as_bytes(), from.map(Into::into))? {
            ClientMsg::SendToRun { from, text, .. } => Ok((from, text)),
            _ => unreachable!(),
        }
    }

    #[test]
    fn hub_commands_build() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let build = |cmd, stdin: &str| build_hub_cmd(cmd, stdin.as_bytes());
        let spawn = |task: &[&str]| HubCliCmd::Spawn {
            name: "api".into(),
            worktree: true,
            model: Some("opus".into()),
            effort: None,
            task: words(task),
        };
        for (task, stdin) in [
            (&["-"][..], " fix\nit \n"),
            (&[], "fix\nit"),
            (&["fix\nit"], "no"),
        ] {
            let want = HubCmd::Spawn {
                name: "api".into(),
                task: "fix\nit".into(),
                worktree: true,
                model: Some("opus".into()),
                effort: None,
            };
            assert_eq!(build(spawn(task), stdin).unwrap(), want);
        }
        let e = build(spawn(&["-"]), " \n").unwrap_err().to_string();
        assert_eq!(e, "empty task");
        let done = HubCliCmd::Done {
            result: words(&["all", "good"]),
        };
        assert_eq!(
            build(done, "").unwrap(),
            HubCmd::Done {
                result: "all good".into()
            }
        );
        assert!(build(HubCliCmd::Log { text: vec![] }, "x").is_err());
    }

    #[test]
    fn hub_status_keeps_what_is_missing() {
        let status = |json: Option<&str>, summary: Option<&str>| {
            build_hub_cmd(
                HubCliCmd::Status {
                    json: json.map(Into::into),
                    summary: summary.map(Into::into),
                },
                std::io::empty(),
            )
        };
        let Ok(HubCmd::Status { summary, threads }) = status(
            Some(
                r#"{"threads": [{"text": "a", "state": "Waiting"}, {"text": "b"}, "c",
                {"text": "d", "state": "done"}]}"#,
            ),
            None,
        ) else {
            panic!("expected a status");
        };
        assert_eq!(summary, None);
        let states: Vec<_> = threads.unwrap().into_iter().map(|t| t.state).collect();
        use ThreadState::*;
        assert_eq!(states, [Waiting, Open, Open, Done]);
        let Ok(HubCmd::Status { summary, threads }) = status(Some(r#"{"summary": "s"}"#), None)
        else {
            panic!("expected a status");
        };
        assert_eq!((summary.as_deref(), threads), (Some("s"), None));
        assert!(status(None, Some("s")).is_ok());
        assert!(status(None, None).is_err());
        assert!(status(Some("{}"), None).is_err());
        assert!(status(Some("[]"), None).is_err());
        assert!(
            status(
                Some(r#"{"threads": [{"text": "a", "state": "later"}]}"#),
                None
            )
            .is_err()
        );
        assert!(status(Some(r#"{"threads": [{"state": "open"}]}"#), None).is_err());
        // `-` reads the given stdin, not the process's own (whose lock is held by the caller).
        let _lock = std::io::stdin().lock();
        let cmd = build_hub_cmd(
            HubCliCmd::Status {
                json: Some("-".into()),
                summary: None,
            },
            r#"{"summary": "piped"}"#.as_bytes(),
        );
        assert!(matches!(cmd, Ok(HubCmd::Status { summary: Some(s), .. }) if s == "piped"));
    }

    #[test]
    fn session_file_parses_and_prefers_its_cwd_and_name() {
        let f = parse_session_file(
            r#"{"pid":1,"sessionId":"abc","cwd":"/work/app","name":"fix login"}"#,
        )
        .unwrap();
        assert_eq!(
            f,
            ClaudeSessionFile {
                session_id: "abc".into(),
                cwd: Some("/work/app".into()),
                name: Some("fix login".into()),
            }
        );
        assert!(parse_session_file("{}").is_none());
        assert!(parse_session_file("nope").is_none());
        let here = Path::new("/drifted/sub");
        let (cwd, title) = adopt_target(Some(&f), "abc", None, None, here);
        assert_eq!((cwd, title.as_str()), ("/work/app".into(), "fix login"));
        // Explicit flags win; a file for another session is ignored.
        let (cwd, title) =
            adopt_target(Some(&f), "abc", Some("/x".into()), Some(" t ".into()), here);
        assert_eq!((cwd, title.as_str()), ("/x".into(), "t"));
        let (cwd, title) = adopt_target(Some(&f), "other", None, None, here);
        assert_eq!((cwd, title.as_str()), (here.to_path_buf(), "sub"));
        let (_, title) = adopt_target(None, "abc", None, None, here);
        assert_eq!(title, "sub");
    }

    #[test]
    fn adopt_msg_carries_session_and_pid() {
        match adopt_msg("p".into(), "/w".into(), "abc".into(), Some(7), "t".into()) {
            ClientMsg::AdoptSession {
                project_id,
                cwd,
                agent,
                agent_session_id,
                pid,
                title,
            } => {
                assert_eq!(
                    (
                        project_id.as_str(),
                        cwd,
                        agent.as_str(),
                        agent_session_id.as_str()
                    ),
                    ("p", "/w".into(), "claude", "abc")
                );
                assert_eq!((pid, title.as_str()), (Some(7), "t"));
            }
            _ => panic!("expected AdoptSession"),
        }
    }

    #[test]
    fn send_msg_joins_words_or_reads_stdin() {
        assert_eq!(
            sent(&["a", "b"], "ignored", None).unwrap(),
            ("external".into(), "a b".into())
        );
        assert_eq!(
            sent(&["-"], "from stdin\n", Some("bot")).unwrap(),
            ("bot".into(), "from stdin".into())
        );
        assert_eq!(sent(&[], "piped", None).unwrap().1, "piped");
        assert!(sent(&[], "  \n", None).is_err());
        // A trailing `--from NAME` is the sender, not text.
        assert_eq!(
            sent(&["p95", "is", "240ms", "--from", "grafana"], "", None).unwrap(),
            ("grafana".into(), "p95 is 240ms".into())
        );
        assert_eq!(
            sent(&["p95", "--from=grafana"], "", None).unwrap(),
            ("grafana".into(), "p95".into())
        );
        assert_eq!(
            sent(&["x", "--from", "a"], "", Some("b")).unwrap().1,
            "x --from a"
        );
        assert_eq!(
            sent(&["--from", "g"], "stdin", None).unwrap(),
            ("g".into(), "stdin".into())
        );
        assert!(sent(&["  "], "", None).is_err());
    }

    #[test]
    fn new_run_msg_carries_in_place() {
        for flag in [true, false] {
            let m = new_run_msg(
                "p".into(),
                "r".into(),
                Target::LocalMerge,
                false,
                flag,
                RunReviewer::Builtin,
                flag,
            );
            assert!(matches!(
                m,
                ClientMsg::NewRun { in_place, approve_findings, target: Target::LocalMerge, .. }
                    if in_place == flag && approve_findings == flag
            ));
        }
    }

    #[test]
    fn stats_text_renders_windows() {
        use mimir_core::usage::{ModelTokens, ProjectTokens, TokenTotals, TokenWindow};
        let opus = ModelTokens {
            input: 100,
            output: 50,
            cache_read: 900,
            cache_write: 0,
            turns: 4,
        };
        let mut totals = TokenTotals {
            input: 100,
            output: 50,
            cache_read: 900,
            turns: 4,
            ..Default::default()
        };
        totals.models.insert("claude-opus-5-5".into(), opus.clone());
        let s = TokenStats {
            computed_at: 0,
            windows: vec![TokenWindow {
                days: 7,
                totals,
                projects: vec![ProjectTokens {
                    name: "mimir".into(),
                    tokens: opus,
                }],
                sessions: 2,
                first_turn_sum: 60_000,
            }],
        };
        let t = stats_text(&s);
        assert!(
            t.contains("last 7 days: 1.1k tokens in 4 turns, 2 sessions"),
            "{t}"
        );
        assert!(t.contains("context per turn 250  first turn 30.0k"), "{t}");
        assert!(t.contains("cache hits 90%"), "{t}");
        assert!(t.contains("opus-5-5"), "{t}");
        assert!(t.contains("(100%)"), "{t}");
        assert!(t.contains("mimir"), "{t}");
    }

    #[test]
    fn usage_text_renders_windows() {
        use mimir_core::usage::UsageWindow;
        let u = AgentUsage {
            agent: "claude".into(),
            plan: Some("team · max 5x".into()),
            windows: vec![
                UsageWindow {
                    key: "session".into(),
                    label: "Current session".into(),
                    percent: 50.0,
                    resets_at: Some(1000 + 2 * 3600 + 14 * 60),
                },
                UsageWindow {
                    key: "week".into(),
                    label: "Current week (all models)".into(),
                    percent: 5.0,
                    resets_at: None,
                },
            ],
            fetched_at: 1000 - 300,
            error: Some("boom".into()),
            history: Default::default(),
        };
        let t = usage_text(&[u], 1000);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "claude (team · max 5x)");
        assert!(
            lines[1].contains("Current session")
                && lines[1].contains(" 50%")
                && lines[1].ends_with("resets in 2h 14m"),
            "{t}"
        );
        assert!(lines[1].contains(&format!("{}{}", "█".repeat(10), "░".repeat(10))));
        assert!(lines[2].ends_with("  5%"), "{t}");
        assert_eq!(lines[3], "  error: boom");
        assert_eq!(lines[4], "  updated 5m ago");
    }

    #[test]
    fn findings_are_normalized() {
        let v = json!([
            {"severity": "BLOCKING", "worker": 2, "file": "a.rs", "line": "42", "text": "bad"},
            {"severity": "nit", "message": "meh"},
            {"severity": "blocking", "level": "Major", "text": "lvl"}
        ]);
        let f = parse_findings(&v).unwrap();
        assert_eq!(f[0].severity, Severity::Blocking);
        assert_eq!(f[0].worker.as_deref(), Some("2"));
        assert_eq!(f[0].line, Some(42));
        assert_eq!(f[1].severity, Severity::Nit);
        assert_eq!(f[1].text, "meh");
        assert_eq!(f[0].level, None);
        assert_eq!(f[1].level.as_deref(), Some("nit"));
        assert_eq!(f[2].level.as_deref(), Some("major"));
        let m = parse_findings(&json!([{"severity": "major", "text": "x"}])).unwrap();
        assert_eq!(m[0].level.as_deref(), Some("major"));
        assert_eq!(m[0].severity, Severity::Blocking);
        assert_eq!(parse_findings(&json!({"items": []})).unwrap().len(), 0);
        assert!(parse_findings(&json!([{"severity": "nit"}])).is_err());
    }

    #[test]
    fn tasks_and_questions() {
        let t =
            parse_tasks(&json!({"tasks": [{"title": "a", "files": "x.rs", "worker": "worker-2"}]}))
                .unwrap();
        assert_eq!(t[0].files, ["x.rs"]);
        assert_eq!(t[0].worker, Some(2));
        assert_eq!(t[0].model, None);
        let t = parse_tasks(
            &json!([{"title": "a", "model": "Sonnet"}, {"title": "b", "model": "gpt-9"}]),
        )
        .unwrap();
        assert_eq!(t[0].model.as_deref(), Some("sonnet"));
        assert_eq!(t[1].model, None);
        let t = parse_tasks(&json!([
            {"title": "a", "effort": "High"},
            {"title": "b", "effort": "extreme"},
            {"title": "c"}
        ]))
        .unwrap();
        assert_eq!(t[0].effort.as_deref(), Some("high"));
        assert_eq!(t[1].effort, None);
        assert_eq!(t[2].effort, None);
        let q = parse_questions(&json!(["plain?", {"question": "pick", "options": ["a", "b"]}]))
            .unwrap();
        assert_eq!(q[0].text, "plain?");
        assert_eq!(q[1].options, ["a", "b"]);
    }

    #[test]
    fn simple_reports() {
        let r = build_report(ReportCmd::Progress {
            pct: "50%".into(),
            note: vec!["half".into(), "way".into()],
        })
        .unwrap();
        assert_eq!(
            r,
            Report::Progress {
                pct: 50,
                note: "half way".into()
            }
        );
        let r = build_report(ReportCmd::Approve { note: vec![] }).unwrap();
        assert_eq!(r, Report::Approve { note: None });
        let r = build_report(ReportCmd::Context {
            title: None,
            invariants: vec![],
            json: Some(r#"{"title": "T", "figured_out": ["a"]}"#.into()),
            facts: vec!["b".into()],
        })
        .unwrap();
        assert_eq!(
            r,
            Report::Context {
                title: Some("T".into()),
                figured_out: vec!["b".into(), "a".into()],
                invariants: vec![],
            }
        );
        let r = build_report(ReportCmd::Context {
            title: None,
            invariants: vec!["x".into()],
            json: Some(r#"{"invariants": ["y"]}"#.into()),
            facts: vec![],
        })
        .unwrap();
        assert_eq!(
            r,
            Report::Context {
                title: None,
                figured_out: vec![],
                invariants: vec!["x".into(), "y".into()],
            }
        );
        assert!(
            build_report(ReportCmd::PrDraft {
                title: None,
                body: None,
                json: None
            })
            .is_err()
        );
    }

    #[test]
    fn table() {
        let mut st = AppState::default();
        let mut r = Run::new("abcd1234".into(), "p".into(), "Add a thing".into());
        r.created_at = 100;
        st.runs.push(r);
        let t = runs_table(&st, 3, 190);
        assert!(t.starts_with("ID"));
        assert!(t.contains("r-abcd  Queued"));
        assert!(t.contains("1m"));
        assert!(t.trim_end().ends_with("Add a thing"));
    }
}
