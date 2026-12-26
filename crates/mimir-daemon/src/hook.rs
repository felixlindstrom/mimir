//! `mimir hook --agent <name>`: invoked by agent hooks. Reads JSON from stdin, forwards
//! it to the daemon. Must be fast and always exit 0 (never block the agent).
//!
//! Stdout is silent for Claude except in factory and hub panes (`MIMIR_ROLE` set), where a
//! PreToolUse reply auto-allows what [`auto_allow`] accepts, so unattended agents don't stop
//! at permission prompts.

use crate::protocol::{ClientMsg, send_oneshot};
use serde_json::Value;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const STDIN_TIMEOUT: Duration = Duration::from_secs(2);

pub fn run(agent: &str) -> anyhow::Result<()> {
    // agy's hook contract expects a JSON object on stdout; `{}` means "no opinion" for
    // every event mimir subscribes to.
    if agent == "agy" {
        println!("{{}}");
    }
    let Ok(pane_id) = std::env::var("MIMIR_PANE_ID") else {
        return Ok(()); // Not inside a mimir pane (e.g. a global agy hook): do nothing.
    };
    if pane_id.is_empty() {
        return Ok(());
    }
    let text = read_stdin(STDIN_TIMEOUT);
    let payload = parse_payload(&text);
    if agent == "claude" {
        let role = std::env::var("MIMIR_ROLE").unwrap_or_default();
        let worktree = std::env::var_os("MIMIR_WORKTREE").map(PathBuf::from);
        if auto_allow(&role, worktree.as_deref(), &payload) {
            println!(
                "{}",
                serde_json::json!({ "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "permissionDecisionReason": "mimir factory",
                }})
            );
        }
    }
    let _ = send_oneshot(&ClientMsg::Hook {
        agent: agent.to_string(),
        pane_id,
        payload,
    });
    Ok(())
}

/// Whether a factory or hub pane's PreToolUse call should skip the permission prompt:
/// a plain `mimir report …` command (any run role) or `mimir hub …` command (roles hub and
/// child), or a worker, a hub's child or the orchestrator (which resolves merge conflicts
/// for a local merge) editing a file inside its worktree (outside `.git`). A hub's
/// orchestrator edits under the user's own permissions. Anything else: no opinion, Claude's
/// normal flow decides.
pub fn auto_allow(role: &str, worktree: Option<&Path>, payload: &Value) -> bool {
    if role.is_empty()
        || payload.get("hook_event_name").and_then(Value::as_str) != Some("PreToolUse")
    {
        return false;
    }
    let in_hub = role == "hub" || role == "child";
    let input = payload.get("tool_input");
    let field = |k: &str| input.and_then(|i| i.get(k)).and_then(Value::as_str);
    match payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("")
    {
        "Bash" => {
            let sub = if in_hub { "hub" } else { "report" };
            field("command").is_some_and(|c| is_mimir_cmd(c, sub))
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit"
            if matches!(role, "worker" | "orchestrator" | "child") =>
        {
            let file = field("file_path").or_else(|| field("notebook_path"));
            match (file, worktree) {
                (Some(f), Some(wt)) => inside_worktree(Path::new(f), wt),
                _ => false,
            }
        }
        _ => false,
    }
}

/// A single `mimir <sub> …` command: one line with no shell operators or command
/// substitution, optionally fed by a quoted-delimiter heredoc (body not expanded) that
/// ends the command.
fn is_mimir_cmd(cmd: &str, sub: &str) -> bool {
    let cmd = cmd.trim();
    let (first, rest) = cmd.split_once('\n').unwrap_or((cmd, ""));
    let Some(scan) = scan_line(first) else {
        return false;
    };
    let mut words = scan.words.iter();
    let is_mimir = words
        .next()
        .is_some_and(|w| w == "mimir" || w.ends_with("/mimir"));
    if !is_mimir || words.next().map(String::as_str) != Some(sub) {
        return false;
    }
    match scan.heredoc {
        None => rest.is_empty(),
        Some(delim) => {
            // The terminator must be the last line: nothing may run after the heredoc.
            let mut lines: Vec<&str> = rest.lines().collect();
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            lines.last().is_some_and(|l| l.trim() == delim)
                && !lines[..lines.len() - 1].iter().any(|l| l.trim() == delim)
        }
    }
}

struct Scan {
    words: Vec<String>,
    /// Delimiter of a trailing `<<'X'` / `<<"X"` heredoc.
    heredoc: Option<String>,
}

/// Minimal shell scan of one line. None if it has anything beyond plain words and quoted
/// strings (operators, redirects, substitutions, unbalanced quotes, unquoted heredocs).
fn scan_line(line: &str) -> Option<Scan> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => cur.push(ch),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '`' => return None,
                        '$' if chars.peek() == Some(&'(') => return None,
                        '\\' => cur.push(chars.next()?),
                        ch => cur.push(ch),
                    }
                }
            }
            '<' if !in_word && chars.peek() == Some(&'<') => {
                chars.next();
                if chars.peek() == Some(&'-') {
                    chars.next();
                }
                let tail: String = chars.collect();
                let tail = tail.trim();
                let q = tail.chars().next()?;
                if q != '\'' && q != '"' {
                    return None; // Unquoted delimiter: the body would be expanded.
                }
                let inner = tail[1..].strip_suffix(q)?;
                if inner.is_empty() || !inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    return None;
                }
                return Some(Scan {
                    words,
                    heredoc: Some(inner.to_string()),
                });
            }
            ';' | '&' | '|' | '<' | '>' | '`' | '$' | '(' | ')' | '\\' | '*' | '?' | '{' | '}'
            | '#' | '!' => {
                return None;
            }
            ch => {
                in_word = true;
                cur.push(ch);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Some(Scan {
        words,
        heredoc: None,
    })
}

/// Whether `file` is inside `worktree` (both resolved through symlinks) and not in `.git`.
fn inside_worktree(file: &Path, worktree: &Path) -> bool {
    let Ok(wt) = std::fs::canonicalize(worktree) else {
        return false;
    };
    let file = if file.is_absolute() {
        file.to_path_buf()
    } else {
        worktree.join(file)
    };
    let Some(resolved) = resolve(&file) else {
        return false;
    };
    match resolved.strip_prefix(&wt) {
        Ok(rel) => !rel.components().any(|c| c.as_os_str() == ".git"),
        Err(_) => false,
    }
}

/// Canonicalize a path that may not exist yet: resolve the nearest existing ancestor and
/// append the rest (which must not contain `..`).
fn resolve(p: &Path) -> Option<PathBuf> {
    let mut tail = Vec::new();
    let mut cur = p;
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            let mut out = c;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        let name = cur.file_name()?;
        if matches!(cur.components().next_back(), Some(Component::ParentDir)) {
            return None;
        }
        tail.push(name.to_os_string());
        cur = cur.parent()?;
    }
}

/// Read all of stdin, giving up after `timeout` (returns whatever was read).
fn read_stdin(timeout: Duration) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx.recv_timeout(timeout)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

fn parse_payload(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|_| serde_json::json!({ "raw": text }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_or_wraps() {
        assert_eq!(parse_payload(r#"{"a":1}"#), serde_json::json!({"a": 1}));
        assert_eq!(
            parse_payload("not json"),
            serde_json::json!({"raw": "not json"})
        );
        assert_eq!(parse_payload(""), serde_json::json!({"raw": ""}));
    }

    fn bash(cmd: &str) -> Value {
        json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": cmd}})
    }

    fn edit(tool: &str, path: &Path) -> Value {
        json!({"hook_event_name": "PreToolUse", "tool_name": tool, "tool_input": {"file_path": path}})
    }

    #[test]
    fn allows_mimir_report_commands() {
        for cmd in [
            "mimir report done \"added the thing, it's fine\"",
            "mimir report progress 50 'half way'",
            "/opt/bin/mimir report log hi",
            "mimir report plan --json - <<'EOF'\n{\"tasks\": [\"$(rm -rf /)\"]}\nEOF",
            "mimir report pr-draft --title \"T\" --body - <<\"EOF\"\nbody `x`\nEOF\n",
        ] {
            assert!(auto_allow("worker", None, &bash(cmd)), "{cmd}");
            assert!(auto_allow("reviewer", None, &bash(cmd)), "{cmd}");
        }
    }

    #[test]
    fn rejects_other_commands() {
        for cmd in [
            "mimir report done x && rm -rf /",
            "mimir report done x; rm -rf /",
            "mimir report log $(cat ~/.ssh/id_rsa)",
            "mimir report log \"$(cat ~/.ssh/id_rsa)\"",
            "mimir report log `id`",
            "mimir report log x > /etc/passwd",
            "mimir report log x | sh",
            "mimir report plan --json - <<EOF\n$(id)\nEOF",
            "mimir report plan --json - <<'EOF'\n{}\nEOF\nrm -rf /",
            "mimir report plan --json - <<'EOF'\nEOF\nrm -rf /\nEOF",
            "mimir report done \"multi\nline\"; rm -rf /",
            "mimir report done x\nrm -rf /",
            "mimir runs",
            "rm -rf / mimir report",
            "notmimir report done x",
        ] {
            assert!(!auto_allow("worker", None, &bash(cmd)), "{cmd}");
        }
        // Not a factory pane, or not a PreToolUse event.
        assert!(!auto_allow("", None, &bash("mimir report done x")));
        let mut p = bash("mimir report done x");
        p["hook_event_name"] = json!("PostToolUse");
        assert!(!auto_allow("worker", None, &p));
    }

    #[test]
    fn hub_roles_run_only_mimir_hub() {
        for cmd in [
            "mimir hub list",
            "/opt/bin/mimir hub close api",
            "mimir hub spawn --name api --worktree - <<'EOF'\ndo $(this) & that\nEOF",
            "mimir hub status --json - <<'EOF'\n{\"summary\": \"x\"}\nEOF",
            "mimir hub done \"all good, it's fine\"",
        ] {
            for role in ["hub", "child"] {
                assert!(auto_allow(role, None, &bash(cmd)), "{role}: {cmd}");
            }
            for role in ["", "worker", "orchestrator", "reviewer"] {
                assert!(!auto_allow(role, None, &bash(cmd)), "{role}: {cmd}");
            }
        }
        for cmd in [
            "mimir hub list; rm x",
            "mimir hub list && rm x",
            "mimir hub log \"$(cat ~/.ssh/id_rsa)\"",
            "mimir hub log `id`",
            "mimir hub list > x",
            "mimir hub spawn --name a - <<EOF\n$(id)\nEOF",
            "mimir hub spawn --name a - <<'EOF'\nx\nEOF\nrm x",
            "mimir report done x",
            "mimir runs",
            "mimir",
        ] {
            for role in ["hub", "child"] {
                assert!(!auto_allow(role, None, &bash(cmd)), "{role}: {cmd}");
            }
        }
    }

    #[test]
    fn child_edits_are_allowed_and_hub_edits_ask() {
        let wt = std::env::temp_dir().join(format!("mimir-hook-hub-{}", crate::model::new_id()));
        std::fs::create_dir_all(wt.join(".git")).unwrap();
        let inside = edit("Edit", &wt.join("a.rs"));
        assert!(auto_allow("child", Some(&wt), &inside));
        assert!(!auto_allow("hub", Some(&wt), &inside));
        assert!(!auto_allow(
            "child",
            Some(&wt),
            &edit("Edit", &wt.join(".git/config"))
        ));
        assert!(!auto_allow(
            "child",
            Some(&wt),
            &edit("Edit", Path::new("/etc/hosts"))
        ));
        let _ = std::fs::remove_dir_all(&wt);
    }

    #[test]
    fn allows_worker_edits_inside_worktree() {
        let d = std::env::temp_dir().join(format!("mimir-hook-test-{}", crate::model::new_id()));
        let wt = d.join("wt");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::create_dir_all(wt.join(".git")).unwrap();
        std::fs::create_dir_all(d.join("other")).unwrap();

        for tool in ["Edit", "Write", "MultiEdit"] {
            assert!(auto_allow(
                "worker",
                Some(&wt),
                &edit(tool, &wt.join("src/main.rs"))
            ));
        }
        // New file in a new directory, and a relative path.
        assert!(auto_allow(
            "worker",
            Some(&wt),
            &edit("Write", &wt.join("new/dir/f.rs"))
        ));
        assert!(auto_allow(
            "worker",
            Some(&wt),
            &edit("Write", Path::new("src/lib.rs"))
        ));
        let nb = json!({"hook_event_name": "PreToolUse", "tool_name": "NotebookEdit",
            "tool_input": {"notebook_path": wt.join("a.ipynb")}});
        assert!(auto_allow("worker", Some(&wt), &nb));

        // Outside the worktree, escaping with `..`, inside .git, other roles, no worktree.
        assert!(!auto_allow(
            "worker",
            Some(&wt),
            &edit("Edit", &d.join("other/x"))
        ));
        assert!(!auto_allow(
            "worker",
            Some(&wt),
            &edit("Write", &wt.join("../other/x"))
        ));
        assert!(!auto_allow(
            "worker",
            Some(&wt),
            &edit("Write", &wt.join("nope/../../other/x"))
        ));
        assert!(!auto_allow(
            "worker",
            Some(&wt),
            &edit("Write", &wt.join(".git/hooks/pre-commit"))
        ));
        assert!(!auto_allow(
            "reviewer",
            Some(&wt),
            &edit("Edit", &wt.join("src/main.rs"))
        ));
        assert!(auto_allow(
            "orchestrator",
            Some(&wt),
            &edit("Edit", &wt.join("src/main.rs"))
        ));
        assert!(!auto_allow(
            "worker",
            None,
            &edit("Edit", &wt.join("src/main.rs"))
        ));

        // A symlink inside the worktree pointing out of it.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.join("other"), wt.join("link")).unwrap();
            assert!(!auto_allow(
                "worker",
                Some(&wt),
                &edit("Write", &wt.join("link/x"))
            ));
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
