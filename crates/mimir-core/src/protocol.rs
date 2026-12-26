//! Client <-> daemon protocol: newline-delimited JSON over a Unix socket.
//! UI-agnostic on purpose: the daemon streams raw PTY bytes; each client does its own
//! terminal emulation, so a future GUI client can reuse the daemon unchanged.

use crate::factory::{AnswerMode, EscalationAction, GateAction, Report, Target};
use crate::hub::HubCmd;
use crate::model::{AppState, Id, UiState};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Which reviewer to start in a normal session.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewTool {
    /// A Claude agent pane primed with a review prompt.
    Builtin,
    /// The external `syna` CLI in a terminal pane.
    Syna,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum NewPane {
    Agent(String),
    Shell,
    Review(ReviewTool),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum ClientMsg {
    /// First message from a UI client. Daemon replies with `State`.
    Hello {
        cols: u16,
        rows: u16,
    },
    /// Subscribe to a pane's output. Daemon replies with `Snapshot`, then streams `Output`.
    /// A client is attached to at most one pane; attaching again replaces it.
    Attach {
        pane_id: Id,
    },
    /// Stop watching the attached pane (a hub's overview shows no pane).
    Detach,
    Input {
        pane_id: Id,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    /// Size of the terminal area the client renders panes into. Applied to all panes.
    Resize {
        cols: u16,
        rows: u16,
    },
    AddProject {
        path: PathBuf,
        name: Option<String>,
        default_agent: Option<String>,
    },
    CreateSession {
        project_id: Id,
        title: String,
        worktree: bool,
        branch: Option<String>,
        agent: String,
        /// Create a hub: the agent becomes a long-lived orchestrator with children.
        #[serde(default)]
        hub: bool,
    },
    /// Turn a normal session into a hub. The agent in `pane_id` becomes the orchestrator: it
    /// is restarted and resumes the same conversation in the same folder.
    MakeHub {
        session_id: Id,
        pane_id: Id,
    },
    /// Sent by `mimir hub`. One-shot connection, no Hello; the daemon replies Notice or
    /// Error. `pane_id` comes from `MIMIR_PANE_ID` and identifies the hub and role.
    Hub {
        pane_id: Id,
        cmd: HubCmd,
    },
    /// Close a hub's child (its worktree stays).
    CloseChild {
        session_id: Id,
        child_id: Id,
    },
    /// Read a built-in subagent's transcript from byte `offset`; replies `SubagentText`.
    ReadSubagent {
        session_id: Id,
        agent_id: String,
        offset: u64,
    },
    /// Take over a Claude Code conversation started outside mimir (`mimir adopt`).
    /// The daemon SIGTERMs `pid` (the original claude process) after a short delay, waits for it
    /// to exit, then creates a session whose agent pane resumes `agent_session_id` in `cwd`.
    AdoptSession {
        project_id: Id,
        cwd: PathBuf,
        agent: String,
        agent_session_id: String,
        pid: Option<u32>,
        title: String,
    },
    AddPane {
        session_id: Id,
        pane: NewPane,
    },
    ClosePane {
        pane_id: Id,
    },
    Archive {
        session_id: Id,
        remove_worktree: bool,
    },
    Unarchive {
        session_id: Id,
    },
    /// Restart an exited pane (resuming the agent conversation if possible).
    RestartPane {
        pane_id: Id,
    },
    /// Compact the context of these agent panes (types `/compact` into them).
    Compact {
        pane_ids: Vec<Id>,
    },
    UpdateUi(UiState),
    /// Sent by `mimir hook`. One-shot connection, no Hello.
    Hook {
        agent: String,
        pane_id: Id,
        payload: serde_json::Value,
    },

    // ---- Build factory ----
    /// Queue a new run. `request` is free text or a Linear key/URL (source is detected).
    /// `target`: open a PR (default) or merge into the base branch locally.
    /// `skip_review`: skip the reviewer and go straight to the gate when the workers are done.
    /// The daemon replies with `FocusRun`.
    NewRun {
        project_id: Id,
        request: String,
        #[serde(default)]
        target: Target,
        #[serde(default)]
        skip_review: bool,
        /// Work directly in the project folder on its checked-out branch, no worktree.
        /// Such runs always land as a local commit (`Target::LocalMerge`).
        #[serde(default)]
        in_place: bool,
        /// Who reviews the rounds: the built-in reviewer pane (default) or the syna
        /// daemon. `skip_review` still wins (no review at all).
        #[serde(default)]
        reviewer: crate::factory::RunReviewer,
        /// Ask the user which review findings go back to the workers before each rework
        /// round (`Run::approve_findings`); false: they go back automatically.
        #[serde(default)]
        approve_findings: bool,
    },
    /// Answer the orchestrator's intake questions: (question id, answer) pairs.
    AnswerIntake {
        run_id: Id,
        answers: Vec<(Id, String)>,
        mode: AnswerMode,
    },
    /// Mark a review finding as overridden (it no longer blocks).
    OverrideFinding {
        run_id: Id,
        finding_id: Id,
    },
    /// Answer `Blocker::Findings`: the findings in `skip` are overridden (with their
    /// original and repeats), the rest of the round's findings go to the workers.
    ApproveFindings {
        run_id: Id,
        #[serde(default)]
        skip: Vec<Id>,
    },
    /// Type a message into one of the run's agent panes (worker, reviewer or orchestrator).
    MessageAgent {
        run_id: Id,
        pane_id: Id,
        text: String,
    },
    /// Sent by `mimir send` (one-shot connection, no Hello): a message for the run's
    /// orchestrator from outside the run. `run_id` is a full id, a short id (r-abcd) or an
    /// id prefix; the daemon replies Notice or Error.
    SendToRun {
        run_id: String,
        from: String,
        text: String,
    },
    /// Answer an agent's question raised on the run screen (`Run::agent_questions`).
    AnswerAgent {
        run_id: Id,
        pane_id: Id,
        text: String,
    },
    /// Ask the reviewer for a full review of the whole diff now.
    FullReview {
        run_id: Id,
    },
    /// Change a run's options after creation; a field that is None stays unchanged.
    /// `skip_review` only affects review rounds that have not started yet; `target`
    /// can change until landing starts. Turning `approve_findings` off while findings wait
    /// for approval sends them all to the workers.
    SetRunOptions {
        run_id: Id,
        #[serde(default)]
        skip_review: Option<bool>,
        #[serde(default)]
        approve_findings: Option<bool>,
        #[serde(default)]
        target: Option<Target>,
    },
    PauseRun {
        run_id: Id,
    },
    ResumeRun {
        run_id: Id,
    },
    AbortRun {
        run_id: Id,
    },
    Gate {
        run_id: Id,
        action: GateAction,
    },
    Escalation {
        run_id: Id,
        action: EscalationAction,
    },
    /// Confirm (`accept`) or decline the orchestrator's pending follow-up plan
    /// (`Run::pending_plan`): a new worker round in the run's worktree.
    FollowUp {
        run_id: Id,
        accept: bool,
    },
    /// Archive a finished (Done/Failed/Discarded) run by hand: stops its orchestrator and
    /// archives its session.
    ArchiveRun {
        run_id: Id,
    },
    /// Change the number of worker slots shared by all runs.
    SetWorkerSlots(u8),
    /// The client rewrote `config.toml`; the daemon re-reads it and applies it to new
    /// runs and stages.
    ReloadConfig,
    /// Sent by `mimir report`. One-shot connection, no Hello. `pane_id` comes from
    /// `MIMIR_PANE_ID` and identifies the run and role.
    Report {
        pane_id: Id,
        report: Report,
    },
    /// Sent by `mimir runs` / `mimir new`: reply with `State` once, without subscribing.
    Query,
    /// Ask the daemon to fetch plan usage now; the daemon rate-limits it.
    RefreshUsage,
    Shutdown,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[allow(clippy::large_enum_variant)] // short-lived, never stored in bulk
pub enum ServerMsg {
    /// Full state; sent after Hello and whenever anything changes.
    State(AppState),
    /// A pane's scrollback followed by its current screen (`pty::snapshot`), sent on
    /// Attach. Fed into a fresh parser, it restores both history and visible state.
    Snapshot {
        pane_id: Id,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    Output {
        pane_id: Id,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    /// Request the client to switch to this session (e.g. right after creating it).
    Focus {
        session_id: Id,
    },
    /// Request the client to show this run (e.g. right after `NewRun`).
    FocusRun {
        run_id: Id,
    },
    /// A piece of a built-in subagent's transcript as plain text lines.
    SubagentText {
        session_id: Id,
        agent_id: String,
        /// Where the piece starts (the request's offset).
        from: u64,
        /// Where to continue reading.
        offset: u64,
        lines: Vec<String>,
    },
    Error(String),
    Notice(String),
}

/// Encode a message as one NDJSON line.
pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    let mut v = serde_json::to_vec(msg).expect("serialize");
    v.push(b'\n');
    v
}

pub fn decode<'a, T: Deserialize<'a>>(line: &'a str) -> anyhow::Result<T> {
    Ok(serde_json::from_str(line.trim_end())?)
}

/// Blocking one-shot send (used by `mimir hook` and other fire-and-forget commands).
pub fn send_oneshot(msg: &ClientMsg) -> anyhow::Result<()> {
    use std::io::Write;
    let mut s = std::os::unix::net::UnixStream::connect(crate::config::Paths::socket())?;
    s.write_all(&encode(msg))?;
    s.flush()?;
    Ok(())
}

/// Base64 encoding for byte payloads (much smaller than JSON number arrays).
mod b64 {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(s.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adopt_session_round_trips() {
        let msg = ClientMsg::AdoptSession {
            project_id: "p1".into(),
            cwd: PathBuf::from("/tmp/x"),
            agent: "claude".into(),
            agent_session_id: "abc-123".into(),
            pid: Some(42),
            title: "fix bug".into(),
        };
        let line = String::from_utf8(encode(&msg)).unwrap();
        match decode::<ClientMsg>(&line).unwrap() {
            ClientMsg::AdoptSession {
                cwd,
                agent_session_id,
                pid,
                title,
                ..
            } => {
                assert_eq!(cwd, PathBuf::from("/tmp/x"));
                assert_eq!(agent_session_id, "abc-123");
                assert_eq!(pid, Some(42));
                assert_eq!(title, "fix bug");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
