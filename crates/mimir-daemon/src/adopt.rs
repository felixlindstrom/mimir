//! Adopt a Claude Code conversation started outside mimir (`mimir adopt`).
//!
//! The original claude process is stopped first (only one process may drive a conversation),
//! then a normal session is created whose agent pane resumes the conversation in its cwd.

use super::dlog;
use super::pty;
use super::server::{Shared, lock, new_agent_pane};
use crate::agents::claude::claude_dirs;
use crate::model::{Id, PaneKind, Session, new_id, now_secs};
use crate::protocol::ServerMsg;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Delay before the original process is signalled: lets the `mimir adopt` CLI print its line
/// and Claude Code record the tool result in the transcript.
const KILL_DELAY: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(200);
const TERM_WAIT: Duration = Duration::from_secs(10);
const KILL_WAIT: Duration = Duration::from_secs(2);

/// Whether `<sessions_dir>/<pid>.json` (Claude Code's per-process session file) names
/// `session_id`. Only then may `pid` be signalled.
pub fn pid_owns_session(sessions_dir: &Path, pid: u32, session_id: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(sessions_dir.join(format!("{pid}.json"))) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| {
            v.get("sessionId")
                .and_then(|s| s.as_str())
                .map(|s| s == session_id)
        })
        .unwrap_or(false)
}

fn alive(pid: u32) -> bool {
    // EPERM still means the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 || *libc::__errno_location() == libc::EPERM }
}

async fn wait_gone(pid: u32, max: Duration) -> bool {
    let mut waited = Duration::ZERO;
    while alive(pid) {
        if waited >= max {
            return false;
        }
        tokio::time::sleep(POLL).await;
        waited += POLL;
    }
    true
}

/// SIGTERM, then SIGKILL; true once the process is gone.
async fn terminate(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    if wait_gone(pid, TERM_WAIT).await {
        return true;
    }
    dlog!("adopt: pid {pid} ignored SIGTERM, sending SIGKILL");
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    wait_gone(pid, KILL_WAIT).await
}

fn already_in_mimir(g: &super::server::Inner, agent_session_id: &str) -> bool {
    g.state.sessions.iter().filter(|s| !s.archived).any(|s| {
        s.panes.iter().any(|p| {
            matches!(&p.kind, PaneKind::Agent { agent_session_id: Some(id), .. }
                if id == agent_session_id)
        })
    })
}

/// Validate synchronously (errors go to `cid`), acknowledge, then stop the original process
/// and create the session in a background task.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn adopt_session(
    shared: &Shared,
    cid: u64,
    project_id: Id,
    cwd: PathBuf,
    agent: String,
    agent_session_id: String,
    pid: Option<u32>,
    title: String,
) {
    {
        let g = lock(shared);
        if g.state.project(&project_id).is_none() {
            return g.error(cid, "no such project");
        }
        if !cwd.is_dir() {
            return g.error(cid, format!("{} is not a directory", cwd.display()));
        }
        if agent_session_id.trim().is_empty() {
            return g.error(cid, "empty agent session id");
        }
        if already_in_mimir(&g, &agent_session_id) {
            return g.error(cid, "this session is already in mimir");
        }
    }
    if let Some(pid) = pid {
        let owned = claude_dirs()
            .map(|(dir, _)| pid_owns_session(&dir.join("sessions"), pid, &agent_session_id))
            .unwrap_or(false);
        if !owned {
            return lock(shared).error(
                cid,
                format!("pid {pid} is not the Claude Code process of session {agent_session_id}"),
            );
        }
    }
    lock(shared).send(
        cid,
        &ServerMsg::Notice(format!("adopting session {agent_session_id}")),
    );
    let shared = shared.clone();
    tokio::spawn(async move {
        tokio::time::sleep(KILL_DELAY).await;
        if let Some(pid) = pid
            && !terminate(pid).await
        {
            dlog!("adopt: pid {pid} did not exit; not creating a session for {agent_session_id}");
            return;
        }
        let mut g = lock(&shared);
        // Re-check: another adoption may have raced us during the wait.
        let Some(project) = g.state.project(&project_id).cloned() else {
            return;
        };
        if already_in_mimir(&g, &agent_session_id) {
            return;
        }
        let agent = if agent.trim().is_empty() {
            project.default_agent.clone()
        } else {
            agent
        };
        let mut pane = new_agent_pane(&agent, cwd);
        pane.kind = PaneKind::Agent {
            agent: agent.clone(),
            agent_session_id: Some(agent_session_id.clone()),
        };
        let pane_id = pane.id.clone();
        let title = if title.trim().is_empty() {
            "adopted".to_string()
        } else {
            title.trim().to_string()
        };
        g.state.sessions.push(Session {
            id: new_id(),
            project_id: project.id,
            title: title.clone(),
            worktree: None,
            panes: vec![pane],
            created_at: now_secs(),
            archived: false,
            run_id: None,
            hub: None,
        });
        if let Err(e) = pty::spawn(&shared, &mut g, &pane_id) {
            dlog!("adopt: could not start agent for {agent_session_id}: {e:#}");
        }
        g.changed();
        dlog!("adopted {agent} session {agent_session_id} as \"{title}\"");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_must_own_the_session() {
        let dir = std::env::temp_dir().join(format!("mimir-test-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("123.json"),
            r#"{"pid":123,"sessionId":"abc","cwd":"/x","name":"n"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("124.json"), "not json").unwrap();
        assert!(pid_owns_session(&dir, 123, "abc"));
        assert!(!pid_owns_session(&dir, 123, "other"));
        assert!(!pid_owns_session(&dir, 124, "abc"));
        assert!(!pid_owns_session(&dir, 125, "abc"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
