//! Claude Code's built-in subagents (its Agent tool), shown read-only in hub sessions.
//!
//! They have no terminal. For a transcript `<dir>/<session>.jsonl` Claude Code writes each
//! one to `<dir>/<session>/subagents/agent-<id>.jsonl` plus `agent-<id>.meta.json`. This
//! module finds them, sums their tokens and renders a transcript as plain text. The main
//! transcript doesn't contain their messages, so counting them doesn't count twice.

use super::factory::describe_tool;
use super::server::{Inner, Shared, lock};
use super::usage::parse_rfc3339;
use crate::agents::{claude, str_field};
use crate::model::{Id, now_secs};
use mimir_core::hub::{Hub, SUBAGENT_CHUNK, Subagent, SubagentState};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SCAN_EVERY: Duration = Duration::from_secs(2);
/// An unfinished subagent whose transcript didn't change for this long counts as stopped.
const RUNNING_FOR: u64 = 10 * 60;
/// How much of a transcript's end is searched for the last tool call.
const TAIL: u64 = 64 * 1024;

/// One transcript of an agent pane, where its subagents are looked up.
#[derive(Clone, Debug)]
pub struct Source {
    pub pane_id: Id,
    pub cwd: PathBuf,
    pub transcript: PathBuf,
    /// When the pane's process started (None: it isn't running). Subagents that were last
    /// active before that died with the previous process.
    pub alive_since: Option<u64>,
}

/// Length and mtime of a file, to skip unchanged ones.
type Stamp = Option<(u64, SystemTime)>;

fn stamp(path: &Path) -> Stamp {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// Remembers which files it has read, so a scan only reads what changed.
#[derive(Default)]
pub struct Scanner {
    seen: HashMap<PathBuf, (Stamp, Stamp)>,
}

impl Scanner {
    /// All subagents of `sources` except the ones in `skip`, oldest first. `prev` is the last
    /// result: unchanged files keep their values, and subagents whose files are gone stay.
    pub fn scan(
        &mut self,
        sources: &[Source],
        prev: &[Subagent],
        skip: &[String],
        now: u64,
    ) -> Vec<Subagent> {
        let skip: HashSet<&str> = skip.iter().map(String::as_str).collect();
        let old: HashMap<&str, &Subagent> = prev.iter().map(|a| (a.id.as_str(), a)).collect();
        let mut out: Vec<Subagent> = Vec::new();
        let mut found: HashSet<String> = HashSet::new();
        for src in sources {
            let dir = src.transcript.with_extension("").join("subagents");
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in entries.flatten() {
                let path = e.path();
                let Some(id) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix("agent-")?.strip_suffix(".jsonl"))
                    .map(str::to_string)
                else {
                    continue;
                };
                if skip.contains(id.as_str()) || found.contains(&id) {
                    continue;
                }
                let mut a = self.read(src, &path, &id, old.get(id.as_str()).copied());
                a.state = state(a.state, a.last_at, src.alive_since, now);
                found.insert(id);
                out.push(a);
            }
        }
        // Files gone, or a pane that was closed: keep what is known.
        for a in prev {
            if !found.contains(&a.id) && !skip.contains(a.id.as_str()) {
                let mut a = a.clone();
                let alive = sources
                    .iter()
                    .find(|s| s.pane_id == a.pane_id)
                    .and_then(|s| s.alive_since);
                a.state = state(a.state, a.last_at, alive, now);
                out.push(a);
            }
        }
        out.sort_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id)));
        out
    }

    /// Read one subagent. Its state is only `Finished` or not here.
    fn read(&mut self, src: &Source, path: &Path, id: &str, old: Option<&Subagent>) -> Subagent {
        let meta_path = path.with_extension("meta.json");
        let stamps = (stamp(path), stamp(&meta_path));
        if let Some(a) = old
            && self.seen.get(path) == Some(&stamps)
        {
            return a.clone();
        }
        let meta: Value = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let text = |k: &str| str_field(&meta, k).map(str::to_string);
        let last_at = stamps
            .0
            .and_then(|(_, t)| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let tokens = claude::transcript_token_totals(path)
            .or_else(|| old.map(|a| a.tokens.clone()))
            .unwrap_or_default();
        let finished = match meta.get("finished").and_then(Value::as_bool) {
            Some(f) => f,
            // A meta file that can't be read (being rewritten) says nothing new.
            None => meta.is_null() && old.is_some_and(|a| a.state == SubagentState::Finished),
        };
        let a = Subagent {
            id: id.to_string(),
            pane_id: src.pane_id.clone(),
            description: text("description")
                .or_else(|| old.map(|a| a.description.clone()))
                .unwrap_or_default(),
            agent_type: text("agentType")
                .or_else(|| old.map(|a| a.agent_type.clone()))
                .unwrap_or_default(),
            model: text("model")
                .or_else(|| old.and_then(|a| a.model.clone()))
                .or_else(|| tokens.models.keys().next().cloned()),
            transcript: path.to_path_buf(),
            state: if finished {
                SubagentState::Finished
            } else {
                SubagentState::Stopped
            },
            doing: last_tool(path, &src.cwd)
                .or_else(|| old.map(|a| a.doing.clone()))
                .unwrap_or_default(),
            tokens,
            started_at: old
                .map(|a| a.started_at)
                .filter(|t| *t > 0)
                .or_else(|| first_timestamp(path))
                .unwrap_or(last_at),
            last_at,
        };
        self.seen.insert(path.to_path_buf(), stamps);
        a
    }
}

/// Finished stays; anything else is running while its agent's process is up and the
/// transcript changed recently (since that process started).
fn state(s: SubagentState, last_at: u64, alive_since: Option<u64>, now: u64) -> SubagentState {
    if s == SubagentState::Finished {
        return s;
    }
    let active = alive_since.is_some_and(|t| last_at >= t) && now < last_at + RUNNING_FOR;
    if active {
        SubagentState::Running
    } else {
        SubagentState::Stopped
    }
}

fn first_timestamp(path: &Path) -> Option<u64> {
    let mut line = String::new();
    BufReader::new(std::fs::File::open(path).ok()?)
        .read_line(&mut line)
        .ok()?;
    let v: Value = serde_json::from_str(&line).ok()?;
    parse_rfc3339(str_field(&v, "timestamp")?)
}

/// The last tool call in the end of a transcript, described like a worker's "doing" line.
fn last_tool(path: &Path, cwd: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(TAIL).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    // Broken first and last lines don't parse and are skipped.
    text.lines()
        .rev()
        .filter(|l| l.contains("\"tool_use\""))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| str_field(v, "type") == Some("assistant"))
        .find_map(|v| {
            blocks(&v)
                .iter()
                .rev()
                .filter(|b| str_field(b, "type") == Some("tool_use"))
                .find_map(|b| describe_block(b, cwd))
        })
}

fn blocks(v: &Value) -> &[Value] {
    v.pointer("/message/content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn describe_block(b: &Value, cwd: &Path) -> Option<String> {
    describe_tool(
        &json!({ "tool_name": b.get("name"), "tool_input": b.get("input") }),
        cwd,
    )
}

/// One transcript line as text: the prompt (`> …`), assistant text, tool calls (`· …`) and
/// the first line of failed tool results (`✕ …`). Thinking and everything else is left out.
pub fn render_lines(line: &str, cwd: &Path) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return vec![];
    };
    let content = v.pointer("/message/content");
    let mut out = Vec::new();
    let mut push = |prefix: &str, text: &str| {
        for l in text.trim_end().lines() {
            let l: String = l
                .replace('\t', "    ")
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            out.push(format!("{prefix}{l}").trim_end().to_string());
        }
    };
    match str_field(&v, "type") {
        Some("user") => {
            if let Some(Value::String(s)) = content {
                push("> ", s);
            }
            for b in blocks(&v) {
                match str_field(b, "type") {
                    Some("text") => push("> ", str_field(b, "text").unwrap_or_default()),
                    Some("tool_result")
                        if b.get("is_error").and_then(Value::as_bool) == Some(true) =>
                    {
                        let text = match b.get("content") {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Array(a)) => a
                                .iter()
                                .find_map(|x| str_field(x, "text"))
                                .unwrap_or_default()
                                .to_string(),
                            _ => String::new(),
                        };
                        let first = text.lines().find(|l| !l.trim().is_empty());
                        push("✕ ", first.unwrap_or("failed").trim());
                    }
                    _ => {}
                }
            }
        }
        Some("assistant") => {
            if let Some(Value::String(s)) = content {
                push("", s);
            }
            for b in blocks(&v) {
                match str_field(b, "type") {
                    Some("text") => push("", str_field(b, "text").unwrap_or_default()),
                    Some("tool_use") => {
                        if let Some(d) = describe_block(b, cwd) {
                            push("· ", &d);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
}

/// Read complete lines from `offset`, about `max` bytes (a longer single line is read
/// whole), and render them. Returns where to continue; a half-written last line is left for
/// the next call.
pub fn read_from(
    path: &Path,
    offset: u64,
    max: u64,
    cwd: &Path,
) -> std::io::Result<(u64, Vec<String>)> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut r = BufReader::new(f);
    let (mut at, mut out, mut buf) = (offset, Vec::new(), Vec::new());
    while at < offset + max {
        buf.clear();
        let n = r.read_until(b'\n', &mut buf)?;
        if n == 0 || buf.last() != Some(&b'\n') || (at > offset && at + n as u64 > offset + max) {
            break;
        }
        at += n as u64;
        out.extend(render_lines(&String::from_utf8_lossy(&buf), cwd));
    }
    Ok((at, out))
}

/// The transcripts of some panes of a session. Shell and other panes have none.
pub fn sources(g: &Inner, session_id: &str, wanted: impl Fn(&str) -> bool) -> Vec<Source> {
    let Some(s) = g.state.session(session_id) else {
        return vec![];
    };
    s.panes
        .iter()
        .filter(|p| wanted(&p.id))
        .flat_map(|p| {
            let alive_since = g
                .panes
                .get(&p.id)
                .filter(|rt| rt.alive)
                .map(|rt| rt.started);
            p.tokens.keys().map(move |t| Source {
                pane_id: p.id.clone(),
                cwd: p.cwd.clone(),
                transcript: PathBuf::from(t),
                alive_since,
            })
        })
        .collect()
}

/// Take over a scan's result. The hub may have changed since the scan started: subagents
/// trimmed meanwhile stay out, and those of a pane that is gone (`alive`) can't be running.
/// `quiet` skips the log (the ones a conversation already had when it became a hub).
/// Returns whether anything changed.
pub fn merge(
    hub: &mut Hub,
    mut found: Vec<Subagent>,
    alive: impl Fn(&str) -> bool,
    quiet: bool,
    now: u64,
) -> bool {
    found.retain(|a| !hub.trimmed_subagents.contains(&a.id));
    for a in &mut found {
        if a.state == SubagentState::Running && !alive(&a.pane_id) {
            a.state = SubagentState::Stopped;
        }
    }
    if found == hub.subagents {
        return false;
    }
    let old = std::mem::replace(&mut hub.subagents, found);
    if !quiet {
        let mut lines = Vec::new();
        for a in &hub.subagents {
            let before = old.iter().find(|o| o.id == a.id);
            let name = if a.description.is_empty() {
                &a.agent_type
            } else {
                &a.description
            };
            if before.is_none() {
                lines.push((a.pane_id.clone(), format!("started subagent \"{name}\"")));
            }
            if a.state == SubagentState::Finished
                && before.is_none_or(|o| o.state != SubagentState::Finished)
            {
                lines.push((a.pane_id.clone(), format!("subagent \"{name}\" finished")));
            }
        }
        for (pane, text) in lines {
            let who = hub.pane_name(&pane);
            hub.log(who, text, now);
        }
    }
    hub.trim();
    true
}

/// One hub to scan: its session id, where to look, what is known and which ids to skip.
type HubScan = (Id, Vec<Source>, Vec<Subagent>, Vec<String>);

/// Keep the subagents of all live hubs up to date.
pub async fn watch(shared: Shared) {
    let mut iv = tokio::time::interval(SCAN_EVERY);
    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut scanner = Scanner::default();
    // Hubs scanned before: what a new hub already has isn't news.
    let mut known: HashSet<Id> = HashSet::new();
    loop {
        iv.tick().await;
        let work: Vec<HubScan> = {
            let g = lock(&shared);
            g.state
                .sessions
                .iter()
                .filter(|s| !s.archived)
                .filter_map(|s| {
                    let h = s.hub.as_ref()?;
                    let src = sources(&g, &s.id, |p| h.role_of(p).is_some());
                    Some((
                        s.id.clone(),
                        src,
                        h.subagents.clone(),
                        h.trimmed_subagents.clone(),
                    ))
                })
                .collect()
        };
        if work.is_empty() {
            continue;
        }
        // One scan at a time: the next one waits for this.
        let res = tokio::task::spawn_blocking(move || {
            let now = now_secs();
            let found: Vec<(Id, Vec<Subagent>)> = work
                .into_iter()
                .map(|(id, src, prev, skip)| (id, scanner.scan(&src, &prev, &skip, now)))
                .collect();
            (scanner, found)
        })
        .await;
        let Ok((sc, found)) = res else {
            scanner = Scanner::default();
            continue;
        };
        scanner = sc;
        let mut g = lock(&shared);
        let g = &mut *g;
        let mut changed = false;
        for (id, list) in found {
            let panes = &g.panes;
            let Some(s) = g.state.session_mut(&id).filter(|s| !s.archived) else {
                continue;
            };
            let Some(hub) = &mut s.hub else { continue };
            let quiet = known.insert(id) && hub.subagents.is_empty();
            let open: Vec<Id> = s.panes.iter().map(|p| p.id.clone()).collect();
            let alive =
                |p: &str| open.iter().any(|o| o == p) && panes.get(p).is_some_and(|rt| rt.alive);
            if merge(hub, list, alive, quiet, now_secs()) {
                s.sample_hub_tokens(now_secs());
                changed = true;
            }
        }
        if changed {
            g.changed();
        }
    }
}

/// `ClientMsg::ReadSubagent`: the transcript is looked up by id, never taken from the client.
pub async fn read(
    shared: &Shared,
    session_id: &str,
    agent_id: &str,
    offset: u64,
) -> Result<(u64, Vec<String>), String> {
    let (path, cwd) = {
        let g = lock(shared);
        let s = g.state.session(session_id).ok_or("no such session")?;
        let a = s
            .hub
            .as_ref()
            .and_then(|h| h.subagents.iter().find(|a| a.id == agent_id))
            .ok_or("no such subagent")?;
        let cwd = s
            .panes
            .iter()
            .find(|p| p.id == a.pane_id)
            .map(|p| p.cwd.clone())
            .unwrap_or_default();
        (a.transcript.clone(), cwd)
    };
    tokio::task::spawn_blocking(move || read_from(&path, offset, SUBAGENT_CHUNK, &cwd))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("could not read the subagent's transcript: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: PathBuf,
        src: Source,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = std::env::temp_dir().join(format!("mimir-sub-{}", crate::model::new_id()));
            std::fs::create_dir_all(dir.join("main/subagents")).unwrap();
            let src = Source {
                pane_id: "o".into(),
                cwd: "/w".into(),
                transcript: dir.join("main.jsonl"),
                alive_since: Some(0),
            };
            Fixture { dir, src }
        }
        fn path(&self, id: &str) -> PathBuf {
            self.dir.join(format!("main/subagents/agent-{id}.jsonl"))
        }
        fn append(&self, id: &str, text: &str) {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.path(id))
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        }
        fn meta(&self, id: &str, text: &str) {
            std::fs::write(self.path(id).with_extension("meta.json"), text).unwrap();
        }
        fn scan(&self, sc: &mut Scanner, prev: &[Subagent], now: u64) -> Vec<Subagent> {
            sc.scan(std::slice::from_ref(&self.src), prev, &[], now)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn assistant(id: &str, output: u64, block: Value) -> String {
        json!({"type": "assistant", "timestamp": "2026-12-26T14:28:26.728Z", "message": {
            "id": id, "model": "claude-opus-5-5", "content": [block],
            "usage": {"input_tokens": 1, "output_tokens": output}}})
        .to_string()
            + "\n"
    }
    fn bash(cmd: &str) -> Value {
        json!({"type": "tool_use", "name": "Bash", "input": {"command": cmd}})
    }

    #[test]
    fn states_tokens_and_partial_lines() {
        let f = Fixture::new();
        let now = now_secs();
        let mut sc = Scanner::default();
        f.append("a", &assistant("m1", 10, bash("ls")));
        f.meta(
            "a",
            r#"{"agentType":"general-purpose","description":"Look","model":"claude-opus-5-5"}"#,
        );
        f.append("b", &assistant("m1", 5, bash("pwd")));
        f.meta("b", r#"{"description":"Done one","finished":true}"#);
        f.append("c", &assistant("m1", 1, bash("id")));
        f.meta("c", "{ broken");

        let v = f.scan(&mut sc, &[], now);
        let get = |v: &[Subagent], id: &str| v.iter().find(|a| a.id == id).unwrap().clone();
        assert_eq!(v.len(), 3);
        let a = get(&v, "a");
        assert_eq!(a.state, SubagentState::Running);
        assert_eq!(
            (a.description.as_str(), a.agent_type.as_str()),
            ("Look", "general-purpose")
        );
        assert_eq!((a.tokens.output, a.doing.as_str()), (10, "$ ls"));
        assert_eq!(a.started_at, 1_798_295_306);
        assert_eq!(get(&v, "b").state, SubagentState::Finished);
        assert_eq!(get(&v, "c").state, SubagentState::Running);
        assert_eq!(get(&v, "c").model.as_deref(), Some("claude-opus-5-5"));

        // Nothing changed: the same values. A half-written line counts once complete.
        assert_eq!(f.scan(&mut sc, &v, now), v);
        let line = assistant("m2", 7, bash("cargo test"));
        let (head, tail) = line.split_at(40);
        f.append("a", head);
        let v = f.scan(&mut sc, &v, now);
        assert_eq!(
            (get(&v, "a").tokens.output, get(&v, "a").doing.as_str()),
            (10, "$ ls")
        );
        f.append("a", tail);
        let v = f.scan(&mut sc, &v, now);
        assert_eq!(
            (get(&v, "a").tokens.output, get(&v, "a").doing.as_str()),
            (17, "$ cargo test")
        );

        // Silent for 10 minutes, a dead pane, or a process started later: stopped.
        let later = f.scan(&mut sc, &v, now + RUNNING_FOR + 5);
        assert_eq!(get(&later, "a").state, SubagentState::Stopped);
        assert_eq!(get(&later, "b").state, SubagentState::Finished);
        assert_eq!(
            get(&f.scan(&mut sc, &later, now), "a").state,
            SubagentState::Running
        );
        for since in [None, Some(now + 100)] {
            let src = Source {
                alive_since: since,
                ..f.src.clone()
            };
            let v = sc.scan(&[src], &v, &[], now);
            assert_eq!(get(&v, "a").state, SubagentState::Stopped, "{since:?}");
        }

        // Files gone: kept with the last known tokens.
        std::fs::remove_file(f.path("a")).unwrap();
        let v = f.scan(&mut sc, &v, now);
        assert_eq!(get(&v, "a").tokens.output, 17);
    }

    #[test]
    fn missing_folder_is_no_subagents() {
        let mut f = Fixture::new();
        f.src.transcript = f.dir.join("other.jsonl");
        assert!(f.scan(&mut Scanner::default(), &[], 1).is_empty());
    }

    #[test]
    fn trimmed_ones_are_counted_once() {
        use mimir_core::hub::SUBAGENTS_MAX;
        let f = Fixture::new();
        let n = SUBAGENTS_MAX + 4;
        for i in 0..n {
            f.append(&format!("x{i}"), &assistant("m", 1, bash("ls")));
            f.meta(&format!("x{i}"), r#"{"finished":true}"#);
        }
        let mut sc = Scanner::default();
        let mut hub = Hub::new("o".into());
        let total = |h: &Hub| {
            h.subagents.iter().map(|a| a.tokens.output).sum::<u64>() + h.retired_tokens.output
        };
        for round in 0..3 {
            let found = sc.scan(
                std::slice::from_ref(&f.src),
                &hub.subagents,
                &hub.trimmed_subagents,
                now_secs(),
            );
            let changed = merge(&mut hub, found, |_| true, true, 1);
            assert_eq!(changed, round == 0);
            assert_eq!(hub.subagents.len(), SUBAGENTS_MAX);
            assert_eq!(total(&hub), n as u64);
        }
        // A scan that started before the trim still brings them: they stay out.
        let stale = sc.scan(std::slice::from_ref(&f.src), &[], &[], now_secs());
        assert_eq!(stale.len(), n);
        merge(&mut hub, stale, |_| true, true, 1);
        assert_eq!(total(&hub), n as u64);
        assert!(hub.log.is_empty());
    }

    #[test]
    fn merge_logs_and_checks_the_pane() {
        let mut hub = Hub::new("o".into());
        let mut a = Subagent {
            id: "a".into(),
            pane_id: "o".into(),
            description: "Look".into(),
            state: SubagentState::Running,
            ..Default::default()
        };
        assert!(merge(&mut hub, vec![a.clone()], |_| true, false, 1));
        assert!(!merge(&mut hub, vec![a.clone()], |_| true, false, 1));
        // The pane went away while the scan ran.
        assert!(merge(&mut hub, vec![a.clone()], |_| false, false, 2));
        assert_eq!(hub.subagents[0].state, SubagentState::Stopped);
        a.state = SubagentState::Finished;
        assert!(merge(&mut hub, vec![a], |_| true, false, 3));
        let log: Vec<&str> = hub.log.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            log,
            ["started subagent \"Look\"", "subagent \"Look\" finished"]
        );
        assert_eq!(hub.log[0].who, "orchestrator");
    }

    #[test]
    fn renders_what_matters() {
        let r = |v: Value| render_lines(&v.to_string(), Path::new("/w"));
        let user = |c: Value| json!({"type": "user", "message": {"content": c}});
        let asst = |c: Value| json!({"type": "assistant", "message": {"content": c}});
        assert_eq!(
            r(user(json!("Do it\nnow\u{1b}[31m"))),
            ["> Do it", "> now[31m"]
        );
        assert_eq!(
            r(asst(json!([
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "Hello\n\nthere"},
                bash("cd /w && cargo test"),
                {"type": "tool_use", "name": "Read", "input": {"file_path": "/w/a.rs"}},
            ]))),
            ["Hello", "", "there", "· $ cargo test", "· reading a.rs"]
        );
        assert_eq!(
            r(user(json!([
                {"type": "tool_result", "content": "fine"},
                {"type": "tool_result", "is_error": true, "content": "\nExit 1\nmore"},
                {"type": "tool_result", "is_error": true, "content": [{"type": "text", "text": "No file"}]},
            ]))),
            ["✕ Exit 1", "✕ No file"]
        );
        assert!(r(json!({"type": "api-request", "message": {"content": "x"}})).is_empty());
        assert!(render_lines("{ half", Path::new("/w")).is_empty());
    }

    #[test]
    fn reads_in_pages() {
        let f = Fixture::new();
        let line = |t: &str| {
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": t}]}})
                .to_string()
                + "\n"
        };
        let long = "y".repeat(500);
        f.append("a", &line("one"));
        f.append("a", &line("two"));
        f.append("a", &line(&long));
        f.append("a", "{\"type\":\"assis");
        let read = |at: u64| read_from(&f.path("a"), at, 120, Path::new("/w")).unwrap();
        let (at, lines) = read(0);
        assert_eq!(lines, ["one"]);
        let (at, lines) = read(at);
        assert_eq!(lines, ["two"]);
        // Longer than a page: still read, whole.
        let (at, lines) = read(at);
        assert_eq!(lines, [long]);
        // A half-written line waits.
        assert_eq!(read(at), (at, vec![]));
        assert_eq!(read(at + 1_000), (at + 1_000, vec![]));
    }
}
