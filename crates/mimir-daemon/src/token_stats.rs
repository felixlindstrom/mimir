//! Token usage of every Claude session on this machine, from the transcripts under
//! `<claude config dir>/projects` (interactive sessions, mimir panes and subagents alike).
//!
//! Scanned incrementally: each transcript is read on from where the previous scan stopped,
//! and only files touched within the longest window are looked at.

use crate::usage::parse_rfc3339;
use mimir_core::usage::{
    ModelTokens, ProjectTokens, TOP_PROJECTS, TokenStats, TokenTotals, TokenWindow,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Window lengths in days, shortest first. The last one bounds what is scanned.
pub const WINDOWS: [u32; 2] = [7, 14];
const DAY: u64 = 86_400;

#[derive(Default)]
pub struct Scanner {
    files: HashMap<PathBuf, FileState>,
}

#[derive(Default)]
struct FileState {
    /// Bytes consumed so far (always at a line boundary).
    offset: u64,
    /// Project of the session, from the first `cwd` seen.
    project: Option<String>,
    /// A subagent transcript: counts towards tokens, not towards sessions.
    subagent: bool,
    /// (unix secs, context tokens) of the session's first main-thread assistant message.
    first: Option<(u64, u64)>,
    /// Usage per message id. Claude Code writes several lines per message; the last wins.
    msgs: HashMap<String, Msg>,
}

struct Msg {
    at: u64,
    model: String,
    tokens: ModelTokens,
}

/// One assistant transcript line with usage.
struct Line {
    id: String,
    at: u64,
    model: String,
    tokens: ModelTokens,
    cwd: Option<String>,
    sidechain: bool,
}

impl Scanner {
    /// Read what's new under `root` and summarize the windows ending at `now`.
    pub fn scan(&mut self, root: &Path, now: u64) -> TokenStats {
        let max_days = *WINDOWS.last().unwrap_or(&14) as u64;
        let cutoff =
            SystemTime::UNIX_EPOCH + Duration::from_secs(now.saturating_sub(max_days * DAY));
        let mut paths = vec![];
        walk(root, &mut paths);
        let mut seen = HashSet::new();
        for p in paths {
            let recent = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .is_ok_and(|t| t >= cutoff);
            if !recent {
                continue;
            }
            let st = self.files.entry(p.clone()).or_insert_with(|| FileState {
                subagent: p.components().any(|c| c.as_os_str() == "subagents"),
                ..Default::default()
            });
            read_new(&p, st);
            seen.insert(p);
        }
        self.files.retain(|p, _| seen.contains(p));
        summarize(self.files.values(), now)
    }
}

/// All `*.jsonl` files below `dir`.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&p, out),
            Ok(t) if t.is_file() && p.extension().is_some_and(|x| x == "jsonl") => out.push(p),
            _ => {}
        }
    }
}

fn read_new(path: &Path, st: &mut FileState) {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return;
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len < st.offset {
        // Truncated or replaced: start over.
        *st = FileState {
            subagent: st.subagent,
            ..Default::default()
        };
    }
    if len == st.offset || f.seek(SeekFrom::Start(st.offset)).is_err() {
        return;
    }
    let mut r = BufReader::new(f);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let Ok(n) = r.read_until(b'\n', &mut buf) else {
            break;
        };
        // EOF or a line still being written: pick it up next time.
        if n == 0 || buf.last() != Some(&b'\n') {
            break;
        }
        st.offset += n as u64;
        if let Some(l) = parse_line(&String::from_utf8_lossy(&buf)) {
            apply(st, l);
        }
    }
}

fn apply(st: &mut FileState, l: Line) {
    if st.project.is_none() {
        st.project = l.cwd.as_deref().map(project_name);
    }
    if st.first.is_none() && !st.subagent && !l.sidechain {
        let t = &l.tokens;
        st.first = Some((l.at, t.input + t.cache_read + t.cache_write));
    }
    st.msgs.insert(
        l.id,
        Msg {
            at: l.at,
            model: l.model,
            tokens: l.tokens,
        },
    );
}

fn parse_line(line: &str) -> Option<Line> {
    if !line.contains("\"assistant\"") || !line.contains("\"usage\"") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let model = v.pointer("/message/model")?.as_str()?;
    if model == "<synthetic>" {
        return None;
    }
    let id = v
        .pointer("/message/id")
        .and_then(Value::as_str)
        .or_else(|| v.get("requestId").and_then(Value::as_str))?;
    let at = parse_rfc3339(v.get("timestamp")?.as_str()?)?;
    let u = v.pointer("/message/usage")?;
    let num = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let tokens = ModelTokens {
        input: num("input_tokens"),
        output: num("output_tokens"),
        cache_read: num("cache_read_input_tokens"),
        cache_write: num("cache_creation_input_tokens"),
        turns: 1,
    };
    if tokens.total() == 0 {
        return None;
    }
    Some(Line {
        id: id.to_string(),
        at,
        model: model.to_string(),
        tokens,
        cwd: v.get("cwd").and_then(Value::as_str).map(str::to_string),
        sidechain: v
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Project of a session's working directory: the directory's name, or for a worktree
/// (`…/worktrees/<project>/<name>` as mimir lays them out, or `<repo>/.claude/worktrees/…`)
/// the project it belongs to.
pub fn project_name(cwd: &str) -> String {
    let comps: Vec<String> = Path::new(cwd)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if let Some(i) = comps.iter().rposition(|c| c == "worktrees") {
        if i >= 2 && comps[i - 1] == ".claude" {
            return comps[i - 2].clone();
        }
        if let Some(p) = comps.get(i + 1) {
            return p.clone();
        }
    }
    comps.last().cloned().unwrap_or_default()
}

fn summarize<'a>(files: impl Iterator<Item = &'a FileState> + Clone, now: u64) -> TokenStats {
    let windows = WINDOWS
        .iter()
        .map(|&days| {
            let since = now.saturating_sub(days as u64 * DAY);
            let mut w = TokenWindow {
                days,
                ..Default::default()
            };
            let mut projects: HashMap<&str, ModelTokens> = HashMap::new();
            for f in files.clone() {
                let project = f.project.as_deref().unwrap_or("other");
                for m in f.msgs.values().filter(|m| m.at >= since) {
                    let mut t = TokenTotals {
                        input: m.tokens.input,
                        output: m.tokens.output,
                        cache_read: m.tokens.cache_read,
                        cache_write: m.tokens.cache_write,
                        turns: m.tokens.turns,
                        ..Default::default()
                    };
                    t.models.insert(m.model.clone(), m.tokens.clone());
                    w.totals.add(&t);
                    projects.entry(project).or_default().add(&m.tokens);
                }
                if let Some((_, ctx)) = f.first.filter(|(at, _)| *at >= since)
                    && !f.subagent
                {
                    w.sessions += 1;
                    w.first_turn_sum += ctx;
                }
            }
            let mut projects: Vec<ProjectTokens> = projects
                .into_iter()
                .map(|(name, tokens)| ProjectTokens {
                    name: name.to_string(),
                    tokens,
                })
                .collect();
            projects.sort_by(|a, b| {
                b.tokens
                    .total()
                    .cmp(&a.tokens.total())
                    .then(a.name.cmp(&b.name))
            });
            projects.truncate(TOP_PROJECTS);
            w.projects = projects;
            w
        })
        .collect();
    TokenStats {
        computed_at: now,
        windows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn line(id: &str, ts: &str, model: &str, cr: u64, out: u64, cwd: &str, side: bool) -> String {
        json!({
            "type": "assistant", "timestamp": ts, "cwd": cwd, "isSidechain": side,
            "message": {"id": id, "model": model, "usage": {
                "input_tokens": 10, "cache_read_input_tokens": cr,
                "cache_creation_input_tokens": 0, "output_tokens": out}}
        })
        .to_string()
            + "\n"
    }

    /// Scans the real transcripts on this machine; run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_scan() {
        let root = crate::agents::claude::claude_dirs()
            .unwrap()
            .0
            .join("projects");
        let now = crate::model::now_secs();
        let t = std::time::Instant::now();
        let mut sc = Scanner::default();
        let s = sc.scan(&root, now);
        let first = t.elapsed();
        let t = std::time::Instant::now();
        sc.scan(&root, now);
        eprintln!("full scan {first:?}, rescan {:?}", t.elapsed());
        for w in &s.windows {
            eprintln!(
                "{}d: {} tokens, {} turns, {:?} ctx/turn, {} sessions, {:?} first turn",
                w.days,
                w.totals.total(),
                w.totals.turns,
                w.context_per_turn(),
                w.sessions,
                w.first_turn_avg()
            );
            for (m, t) in &w.totals.models {
                eprintln!("   {m}: {} turns", t.turns);
            }
            for p in &w.projects {
                eprintln!("   {}: {}", p.name, p.tokens.total());
            }
        }
    }

    #[test]
    fn project_names() {
        assert_eq!(project_name("/home/u/Projects/mimir"), "mimir");
        assert_eq!(
            project_name("/home/u/.local/share/mimir/worktrees/billing/fix-totals"),
            "billing"
        );
        assert_eq!(
            project_name("/home/u/Projects/syna/.claude/worktrees/x"),
            "syna"
        );
    }

    #[test]
    fn scans_incrementally_and_summarizes() {
        let root = std::env::temp_dir().join(format!("mimir-tokens-{}", crate::model::new_id()));
        let dir = root.join("-home-u-Projects-mimir");
        std::fs::create_dir_all(dir.join("s1").join("subagents")).unwrap();
        let main = dir.join("s1.jsonl");
        let now = parse_rfc3339("2026-12-08T12:00:00Z").unwrap();
        let recent = "2026-12-08T10:00:00Z";
        let old = "2026-11-28T10:00:00Z"; // 10 days ago: only in the 14-day window
        let cwd = "/home/u/Projects/mimir";
        // m1 is written twice (streaming); the last line's usage counts.
        std::fs::write(
            &main,
            line("m0", old, "claude-opus-5-5", 40_000, 5, cwd, false)
                + &line("m1", recent, "claude-opus-5-5", 50_000, 1, cwd, false)
                + &line("m1", recent, "claude-opus-5-5", 50_000, 7, cwd, false),
        )
        .unwrap();
        std::fs::write(
            dir.join("s1").join("subagents").join("a.jsonl"),
            line("x1", recent, "claude-haiku-5-5", 1_000, 3, cwd, true),
        )
        .unwrap();

        let mut sc = Scanner::default();
        let s = sc.scan(&root, now);
        let (w7, w14) = (&s.windows[0], &s.windows[1]);
        assert_eq!((w7.days, w14.days), (7, 14));
        assert_eq!(w7.totals.turns, 2);
        assert_eq!(w7.totals.output, 7 + 3);
        assert_eq!(w7.totals.models["claude-opus-5-5"].cache_read, 50_000);
        assert_eq!(w14.totals.turns, 3);
        // The session started 10 days ago: in the 14-day window only, subagent excluded.
        assert_eq!((w7.sessions, w14.sessions), (0, 1));
        assert_eq!(w14.first_turn_avg(), Some(40_010));
        assert_eq!(w14.projects[0].name, "mimir");
        assert_eq!(w14.projects[0].tokens.turns, 3);

        // Appended lines are picked up; earlier ones aren't counted twice.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&main)
            .unwrap();
        f.write_all(line("m2", recent, "claude-sonnet-5-5", 20_000, 2, cwd, false).as_bytes())
            .unwrap();
        // A half-written line waits for the next scan.
        f.write_all(b"{\"type\":\"assistant\"").unwrap();
        drop(f);
        let s = sc.scan(&root, now);
        assert_eq!(s.windows[0].totals.turns, 3);
        assert_eq!(s.windows[1].totals.turns, 4);
        assert_eq!(
            s.windows[0].context_per_turn(),
            Some((50_010 + 1_010 + 20_010) / 3)
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
