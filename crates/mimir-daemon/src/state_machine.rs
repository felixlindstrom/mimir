//! Pane status detection from agent events. Pure logic, unit-tested.

use crate::agents::AgentEvent;
use crate::model::{PaneKind, Session, Status};

/// What the daemon should do after applying an event.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    /// Session/pane changed; persist + broadcast.
    pub changed: bool,
    /// Pane transitioned into Waiting (or Idle after Working): consider a desktop notification.
    pub notify: Option<String>,
}

/// Apply an agent event coming from pane `pane_idx` of `session`.
///
/// - `Working`/`Idle`/`NeedsInput` set the pane status (`NeedsInput` -> `Waiting`).
/// - `SessionStarted` stores the id in the pane's `agent_session_id`.
pub fn apply(session: &mut Session, pane_idx: usize, ev: &AgentEvent) -> Outcome {
    let mut out = Outcome::default();
    if pane_idx >= session.panes.len() {
        return out;
    }
    match ev {
        AgentEvent::SessionStarted { id } => {
            if let PaneKind::Agent {
                agent_session_id, ..
            } = &mut session.panes[pane_idx].kind
                && agent_session_id.as_deref() != Some(id.as_str())
            {
                *agent_session_id = Some(id.clone());
                out.changed = true;
            }
        }
        AgentEvent::Working => set_status(session, pane_idx, Status::Working, &mut out),
        AgentEvent::Idle => set_status(session, pane_idx, Status::Idle, &mut out),
        AgentEvent::NeedsInput => set_status(session, pane_idx, Status::Waiting, &mut out),
    }
    out
}

fn set_status(session: &mut Session, pane_idx: usize, to: Status, out: &mut Outcome) {
    let pane = &mut session.panes[pane_idx];
    let from = pane.status;
    if from == to {
        return;
    }
    pane.status = to;
    out.changed = true;
    out.notify = match (from, to) {
        (_, Status::Waiting) => Some(format!("{}: needs input", session.title)),
        (Status::Working, Status::Idle) => Some(format!("{}: finished", session.title)),
        _ => None,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{AgentAdapter, ClaudeAdapter};
    use crate::model::Pane;
    use serde_json::json;

    fn session() -> Session {
        Session {
            id: "s1".into(),
            project_id: "p1".into(),
            title: "Fix login".into(),
            worktree: None,
            panes: vec![
                Pane {
                    id: "pa".into(),
                    kind: PaneKind::Agent {
                        agent: "claude".into(),
                        agent_session_id: None,
                    },
                    cwd: "/w".into(),
                    title: "claude".into(),
                    status: Status::Idle,
                    last_output: 0,
                    context_tokens: None,
                    tokens: Default::default(),
                    command: None,
                },
                Pane {
                    id: "pb".into(),
                    kind: PaneKind::Shell,
                    cwd: "/w".into(),
                    title: "sh".into(),
                    status: Status::Idle,
                    last_output: 0,
                    context_tokens: None,
                    tokens: Default::default(),
                    command: None,
                },
            ],
            created_at: 0,
            archived: false,
            run_id: None,
            hub: None,
        }
    }

    /// Feed one Claude hook payload through the adapter and the state machine; returns
    /// the merged outcome (changed = any changed, notify = last notify).
    fn feed(s: &mut Session, payload: serde_json::Value) -> Outcome {
        let mut total = Outcome::default();
        for ev in ClaudeAdapter.map_hook(&payload) {
            let o = apply(s, 0, &ev);
            total.changed |= o.changed;
            if o.notify.is_some() {
                total.notify = o.notify;
            }
        }
        total
    }

    const SID: &str = "8f1c2d3e-aaaa-bbbb-cccc-0123456789ab";

    fn hook(event: &str, mode: &str) -> serde_json::Value {
        json!({
            "session_id": SID,
            "transcript_path": "/home/u/.claude/projects/w/8f1c.jsonl",
            "cwd": "/w",
            "hook_event_name": event,
            "permission_mode": mode,
        })
    }
    fn prompt(mode: &str) -> serde_json::Value {
        let mut v = hook("UserPromptSubmit", mode);
        v["prompt"] = json!("please fix the login bug");
        v
    }
    fn tool(event: &str, mode: &str, name: &str, input: serde_json::Value) -> serde_json::Value {
        let mut v = hook(event, mode);
        v["tool_name"] = json!(name);
        v["tool_input"] = input;
        v["tool_use_id"] = json!("toolu_01ABC");
        if event == "PostToolUse" {
            v["tool_response"] = json!({"success": true});
        }
        v
    }
    fn bash(event: &str, cmd: &str) -> serde_json::Value {
        tool(
            event,
            "default",
            "Bash",
            json!({"command": cmd, "description": "run"}),
        )
    }
    fn edit(event: &str) -> serde_json::Value {
        tool(
            event,
            "acceptEdits",
            "Edit",
            json!({"file_path": "/w/src/login.rs", "old_string": "a", "new_string": "b"}),
        )
    }

    #[test]
    fn lifecycle_status_and_notifications() {
        let mut s = session();
        let start = json!({"session_id": SID, "hook_event_name": "SessionStart", "source": "startup",
            "transcript_path": "/t", "cwd": "/w"});
        let o = feed(&mut s, start.clone());
        assert!(o.changed);
        assert_eq!(
            s.panes[0].kind,
            PaneKind::Agent {
                agent: "claude".into(),
                agent_session_id: Some(SID.into())
            }
        );
        // Same id again: no change.
        assert_eq!(feed(&mut s, start), Outcome::default());

        // Prompt -> Working.
        let o = feed(&mut s, prompt("plan"));
        assert!(o.changed);
        assert_eq!(s.panes[0].status, Status::Working);

        // ExitPlanMode waits for approval, then back to Working.
        let o = feed(
            &mut s,
            tool(
                "PreToolUse",
                "plan",
                "ExitPlanMode",
                json!({"plan": "1. fix"}),
            ),
        );
        assert_eq!(s.panes[0].status, Status::Waiting);
        assert_eq!(o.notify.as_deref(), Some("Fix login: needs input"));
        feed(
            &mut s,
            tool(
                "PostToolUse",
                "plan",
                "ExitPlanMode",
                json!({"plan": "1. fix"}),
            ),
        );
        assert_eq!(s.panes[0].status, Status::Working);

        // Edit with a permission prompt first.
        feed(&mut s, edit("PreToolUse"));
        let o = feed(
            &mut s,
            json!({"session_id": SID, "hook_event_name": "Notification",
            "message": "Claude needs your permission to use Edit", "notification_type": "permission_prompt"}),
        );
        assert_eq!(s.panes[0].status, Status::Waiting);
        assert!(o.notify.is_some());
        feed(&mut s, edit("PostToolUse"));
        assert_eq!(s.panes[0].status, Status::Working);

        // Shell commands keep Working.
        feed(
            &mut s,
            bash("PostToolUse", "git push -u origin mimir/fix-login"),
        );
        assert_eq!(s.panes[0].status, Status::Working);

        // Stop -> Idle with a "finished" notification.
        let o = feed(&mut s, hook("Stop", "default"));
        assert_eq!(s.panes[0].status, Status::Idle);
        assert_eq!(o.notify.as_deref(), Some("Fix login: finished"));
    }

    #[test]
    fn notifications() {
        let mut s = session();
        // Idle -> Idle: nothing.
        assert_eq!(feed(&mut s, hook("Stop", "default")).notify, None);
        // Idle -> Working: change, no notify.
        let o = feed(&mut s, prompt("default"));
        assert!(o.changed);
        assert_eq!(o.notify, None);
        // Waiting -> Idle (e.g. user interrupted at a prompt): no "finished".
        apply(&mut s, 0, &AgentEvent::NeedsInput);
        let o = apply(&mut s, 0, &AgentEvent::NeedsInput);
        assert_eq!(o, Outcome::default(), "already waiting");
        let o = apply(&mut s, 0, &AgentEvent::Idle);
        assert!(o.changed);
        assert_eq!(o.notify, None);
        // idle_prompt notification is ignored.
        let o = feed(
            &mut s,
            json!({"session_id": SID, "hook_event_name": "Notification",
            "message": "Claude is waiting for your input", "notification_type": "idle_prompt"}),
        );
        assert_eq!(o.notify, None);
        assert_eq!(s.panes[0].status, Status::Idle);
    }

    #[test]
    fn edge_cases() {
        let mut s = session();
        // Out-of-range pane: no-op.
        assert_eq!(apply(&mut s, 9, &AgentEvent::Working), Outcome::default());
        // SessionStarted on a shell pane: ignored.
        assert_eq!(
            apply(&mut s, 1, &AgentEvent::SessionStarted { id: "x".into() }),
            Outcome::default()
        );
        // Status changes on a shell pane are tracked like any other pane.
        let o = apply(&mut s, 1, &AgentEvent::Working);
        assert!(o.changed);
        assert_eq!(s.panes[1].status, Status::Working);
        assert_eq!(s.panes[0].status, Status::Idle);
    }
}
