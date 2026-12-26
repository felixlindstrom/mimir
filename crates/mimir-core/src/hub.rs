//! Hub sessions: a normal `Session` with one long-lived orchestrator agent that never
//! finishes, plus children (agent panes it starts with `mimir hub spawn`) and the
//! read-only built-in subagents of those agents.
//!
//! A hub is not a factory `Run`: it has no stages, never lands or merges, and only the
//! user's Archive ends it. This module holds the data (persisted in `Session::hub`), the
//! rules for `mimir hub` commands and the prompts; the daemon's `hub` module runs it.

use crate::factory::{LogEntry, TokenSample, effort_alias, model_alias};
use crate::model::{Id, Worktree};
use crate::usage::TokenTotals;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Most children open at the same time.
pub const MAX_OPEN_CHILDREN: usize = 8;
/// Most activity log lines kept.
pub const LOG_MAX: usize = 500;
/// Most closed children kept; older ones only live on in `Hub::retired_tokens`.
pub const CLOSED_CHILDREN_MAX: usize = 50;
/// Most ended built-in subagents kept; older ones only live on in `Hub::retired_tokens`.
pub const SUBAGENTS_MAX: usize = 100;
/// About how much of a subagent's transcript one `ReadSubagent` reads (bytes).
pub const SUBAGENT_CHUNK: u64 = 256 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Hub {
    /// The agent pane that coordinates the hub.
    pub orchestrator_pane: Id,
    /// What the orchestrator is doing now (its last tool call).
    #[serde(default)]
    pub doing: String,
    #[serde(default)]
    pub doing_at: u64,
    /// The orchestrator's own overview (`mimir hub status`).
    #[serde(default)]
    pub summary: String,
    /// When `summary` or `threads` were last reported (0 = never).
    #[serde(default)]
    pub status_at: u64,
    #[serde(default)]
    pub threads: Vec<HubThread>,
    #[serde(default)]
    pub children: Vec<HubChild>,
    /// Built-in subagents of the hub's agents, found next to their transcripts.
    #[serde(default)]
    pub subagents: Vec<Subagent>,
    /// Messages waiting to be typed into the orchestrator or a child.
    #[serde(default)]
    pub inbox: Vec<HubMessage>,
    #[serde(default)]
    pub log: Vec<LogEntry>,
    /// Cumulative token totals of the hub over time.
    #[serde(default)]
    pub token_history: Vec<TokenSample>,
    /// Tokens of children, subagents and panes that are no longer listed.
    #[serde(default)]
    pub retired_tokens: TokenTotals,
    /// Ids of subagents dropped by `trim`, so a scan does not add (and count) them again.
    #[serde(default)]
    pub trimmed_subagents: Vec<String>,
}

/// A line of work the orchestrator keeps track of.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct HubThread {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub state: ThreadState,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ThreadState {
    #[default]
    Open,
    /// Waiting on the user.
    Waiting,
    Done,
}

/// An agent started with `mimir hub spawn`. While it is open its status is its pane's.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct HubChild {
    pub id: Id,
    #[serde(default)]
    pub name: String,
    pub pane_id: Id,
    #[serde(default)]
    pub task: String,
    /// Its own worktree (None: it works in the orchestrator's folder). Never removed by mimir.
    #[serde(default)]
    pub worktree: Option<Worktree>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub doing: String,
    #[serde(default)]
    pub doing_at: u64,
    /// The orchestrator is waiting for a result from it.
    #[serde(default)]
    pub pending: bool,
    /// Its last `mimir hub done` result.
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub closed_at: Option<u64>,
    /// Snapshot taken when it was closed (an open child's tokens are its pane's).
    #[serde(default)]
    pub tokens: TokenTotals,
}

/// A subagent started with the agent's own Agent tool: read-only, it has no terminal.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Subagent {
    /// Claude's agentId.
    pub id: String,
    /// The pane whose agent started it.
    pub pane_id: Id,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub agent_type: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub transcript: PathBuf,
    #[serde(default)]
    pub state: SubagentState,
    #[serde(default)]
    pub doing: String,
    #[serde(default)]
    pub tokens: TokenTotals,
    #[serde(default)]
    pub started_at: u64,
    /// When its transcript last changed.
    #[serde(default)]
    pub last_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SubagentState {
    Running,
    Finished,
    /// Neither finished nor active any more.
    #[default]
    Stopped,
}

/// A message waiting to be typed into one of the hub's panes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct HubMessage {
    pub to_pane: Id,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum HubRole {
    Orchestrator,
    Child,
}

impl HubRole {
    /// The pane's `MIMIR_ROLE`.
    pub fn label(self) -> &'static str {
        match self {
            HubRole::Orchestrator => "hub",
            HubRole::Child => "child",
        }
    }
}

/// A `mimir hub` command.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum HubCmd {
    Spawn {
        #[serde(default)]
        name: String,
        #[serde(default)]
        task: String,
        #[serde(default)]
        worktree: bool,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        effort: Option<String>,
    },
    Send {
        child: String,
        #[serde(default)]
        text: String,
    },
    Close {
        child: String,
    },
    List,
    /// None keeps the old value.
    Status {
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        threads: Option<Vec<HubThread>>,
    },
    Done {
        #[serde(default)]
        result: String,
    },
    Log {
        #[serde(default)]
        text: String,
    },
}

impl Hub {
    pub fn new(orchestrator_pane: Id) -> Hub {
        Hub {
            orchestrator_pane,
            ..Default::default()
        }
    }

    /// Append to the activity log, dropping the oldest lines past `LOG_MAX`.
    pub fn log(&mut self, who: impl Into<String>, text: impl Into<String>, now: u64) {
        self.log.push(LogEntry {
            ts: now,
            who: who.into(),
            text: text.into(),
        });
        let extra = self.log.len().saturating_sub(LOG_MAX);
        self.log.drain(..extra);
    }

    /// The role of a pane in this hub (closed children and other panes have none).
    pub fn role_of(&self, pane_id: &str) -> Option<HubRole> {
        if self.orchestrator_pane == pane_id {
            return Some(HubRole::Orchestrator);
        }
        self.child_by_pane(pane_id).map(|_| HubRole::Child)
    }

    pub fn open_children(&self) -> impl Iterator<Item = &HubChild> {
        self.children.iter().filter(|c| c.closed_at.is_none())
    }

    /// An open child by id or name.
    pub fn find_child(&self, key: &str) -> Result<&HubChild, String> {
        let key = key.trim();
        self.open_children()
            .find(|c| c.id == key)
            .or_else(|| {
                self.open_children()
                    .find(|c| c.name.eq_ignore_ascii_case(key))
            })
            .ok_or_else(|| {
                let names: Vec<&str> = self.open_children().map(|c| c.name.as_str()).collect();
                if names.is_empty() {
                    format!("no open child '{key}' (there are none)")
                } else {
                    format!("no open child '{key}' (open: {})", names.join(", "))
                }
            })
    }

    /// The open child running in a pane.
    pub fn child_by_pane(&self, pane_id: &str) -> Option<&HubChild> {
        self.open_children().find(|c| c.pane_id == pane_id)
    }

    pub fn child_by_pane_mut(&mut self, pane_id: &str) -> Option<&mut HubChild> {
        self.children
            .iter_mut()
            .find(|c| c.closed_at.is_none() && c.pane_id == pane_id)
    }

    /// Display name of a pane's agent, for the log.
    pub fn pane_name(&self, pane_id: &str) -> String {
        if self.orchestrator_pane == pane_id {
            return "orchestrator".into();
        }
        self.children
            .iter()
            .find(|c| c.pane_id == pane_id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "agent".into())
    }

    /// Drop the oldest closed children and ended subagents past their caps, folding their
    /// tokens into `retired_tokens` so totals never shrink.
    pub fn trim(&mut self) {
        let mut closed: Vec<(u64, Id)> = self
            .children
            .iter()
            .filter_map(|c| c.closed_at.map(|at| (at, c.id.clone())))
            .collect();
        if closed.len() > CLOSED_CHILDREN_MAX {
            closed.sort();
            closed.truncate(closed.len() - CLOSED_CHILDREN_MAX);
            let retired = &mut self.retired_tokens;
            self.children.retain(|c| {
                let drop = closed.iter().any(|(_, id)| *id == c.id);
                if drop {
                    retired.add(&c.tokens);
                }
                !drop
            });
        }
        let mut ended: Vec<(u64, String)> = self
            .subagents
            .iter()
            .filter(|a| a.state != SubagentState::Running)
            .map(|a| (a.last_at, a.id.clone()))
            .collect();
        if ended.len() > SUBAGENTS_MAX {
            ended.sort();
            ended.truncate(ended.len() - SUBAGENTS_MAX);
            let ended: std::collections::HashSet<String> =
                ended.into_iter().map(|(_, id)| id).collect();
            let retired = &mut self.retired_tokens;
            let trimmed = &mut self.trimmed_subagents;
            self.subagents.retain(|a| {
                let drop = ended.contains(&a.id);
                if drop {
                    retired.add(&a.tokens);
                    trimmed.push(a.id.clone());
                }
                !drop
            });
        }
    }
}

/// Whether an agent with `role` may run `cmd` now. Pure; the daemon calls it again after
/// anything slow, since the hub may have changed meanwhile.
pub fn check(hub: &Hub, role: HubRole, cmd: &HubCmd) -> Result<(), String> {
    let orchestrator_only = matches!(
        cmd,
        HubCmd::Spawn { .. } | HubCmd::Send { .. } | HubCmd::Close { .. } | HubCmd::Status { .. }
    );
    if orchestrator_only && role != HubRole::Orchestrator {
        return Err("only the hub's orchestrator can do that".into());
    }
    if matches!(cmd, HubCmd::Done { .. }) && role != HubRole::Child {
        return Err("only a child reports `done`; a hub never finishes".into());
    }
    let need = |s: &str, what: &str| {
        if s.trim().is_empty() {
            Err(format!("{what} is empty"))
        } else {
            Ok(())
        }
    };
    match cmd {
        HubCmd::Spawn {
            name,
            task,
            model,
            effort,
            ..
        } => {
            need(name, "the child's name")?;
            need(task, "the child's task")?;
            if name.chars().any(char::is_control) || name.trim().chars().count() > 40 {
                return Err("a child's name is one short line (at most 40 characters)".into());
            }
            if ["orchestrator", "mimir", "you"]
                .iter()
                .any(|r| r.eq_ignore_ascii_case(name.trim()))
            {
                return Err(format!("'{}' can't be a child's name", name.trim()));
            }
            if hub
                .open_children()
                .any(|c| c.name.eq_ignore_ascii_case(name.trim()))
            {
                return Err(format!(
                    "an open child is already called '{}'; send it a message or pick another name",
                    name.trim()
                ));
            }
            if let Some(m) = model
                && model_alias(m).is_none()
            {
                return Err(format!("unknown model '{m}' (haiku, sonnet or opus)"));
            }
            if let Some(e) = effort
                && effort_alias(e).is_none()
            {
                return Err(format!("unknown effort '{e}' (low, medium, high or max)"));
            }
            if hub.open_children().count() >= MAX_OPEN_CHILDREN {
                return Err(format!(
                    "{MAX_OPEN_CHILDREN} children are open already; close one first \
                     (`mimir hub close <child>`)"
                ));
            }
            Ok(())
        }
        HubCmd::Send { child, text } => {
            hub.find_child(child)?;
            need(text, "the message")
        }
        HubCmd::Close { child } => hub.find_child(child).map(|_| ()),
        HubCmd::Status { summary, threads } => {
            if summary.is_none() && threads.is_none() {
                return Err("nothing to update: give a summary or threads".into());
            }
            Ok(())
        }
        HubCmd::Done { result } => need(result, "the result"),
        HubCmd::Log { text } => need(text, "the log line"),
        HubCmd::List => Ok(()),
    }
}

// ---- Prompts ----

/// System prompt of a hub's orchestrator (`--append-system-prompt`, on every start).
pub fn hub_system_prompt() -> String {
    format!(
        "\
# Role: mimir hub

You run a long-lived session with the user, called a hub. It never finishes, never lands and \
never merges by itself; only the user ends it. You work with the user directly and you can \
start children: separate agents in their own terminals, which the user can watch and type into.

## Commands
`mimir hub` is on your PATH and knows who you are (MIMIR_PANE_ID). Use a quoted heredoc \
(<<'EOF') so the shell leaves the text alone. A command that fails says why.
- Start a child (add --worktree for its own git worktree and branch, --model haiku|sonnet|opus \
and --effort low|medium|high|max to choose how strong it is):
  mimir hub spawn --name <short-name> - <<'EOF'
  <the whole task: goal, files, constraints, what to report back>
  EOF
- Message a child (a follow-up task, an answer):
  mimir hub send <child> - <<'EOF'
  ...
  EOF
- List the children: mimir hub list
- Close a child you no longer need: mimir hub close <child>
- Update the overview the user sees:
  mimir hub status --json - <<'EOF'
  {{\"summary\": \"<where things stand, 1-3 sentences>\",
   \"threads\": [{{\"text\": \"<a line of work>\", \"state\": \"open\"}},
               {{\"text\": \"<needs the user>\", \"state\": \"waiting\"}},
               {{\"text\": \"<finished>\", \"state\": \"done\"}}]}}
  EOF
  `threads` replaces the whole list; a key you leave out keeps its old value.
- Note something in the activity log: mimir hub log \"<text>\"

## Rules
- Delegate substantial independent work to children. Your built-in subagents are fine for \
quick lookups. Small things you do yourself.
- A child knows nothing about this conversation: write everything it needs into its task.
- Never give two children that share a folder the same files; use --worktree when they could \
collide. At most {MAX_OPEN_CHILDREN} children can be open at once.
- mimir types a child's result into this session when it is done, stops or exits. Do not poll \
or wait for it: end your turn or carry on with something else.
- Run `mimir hub status` after meaningful changes (work started or finished, a decision, \
something that needs the user), so the summary and threads stay current.
- Keep following the user's own rules on git, commits and merges. mimir never merges or \
deletes a child's worktree: tell the user when one holds work that should be brought in."
    )
}

/// System prompt of a hub's child.
pub fn child_system_prompt(name: &str) -> String {
    format!(
        "\
# Role: mimir child

You are \"{name}\", a child agent of a mimir hub. The hub's orchestrator gave you a task; the \
user can also watch this terminal and type to you.

- Do the task you were given, and only that. Other children may work in the same folder: \
leave files that are not part of your task alone.
- When it is done (or you cannot go on), report once, with everything the orchestrator needs \
to know (what you did or found, where, what is left):
  mimir hub done - <<'EOF'
  <result>
  EOF
  Do this at the end of every task and every follow-up from the orchestrator.
- Do not poll or wait for anyone. After reporting, end your turn and stay available: \
follow-ups are typed into this session.
- Note something worth seeing on the way with: mimir hub log \"<text>\"
- Keep following the user's own rules on git, commits and merges."
    )
}

/// First prompt after an existing conversation was turned into a hub.
pub fn converted_prompt() -> String {
    "This conversation is now a mimir hub: same conversation and folder, but you can start \
     children with `mimir hub spawn` and the user sees an overview of the work. Report that \
     overview now with `mimir hub status --json -`: a short summary and the open threads, from \
     what you already know. Do not start any new work and do not start children; then stop and \
     wait for the user."
        .into()
}

/// A child reported `mimir hub done`.
pub fn child_result(name: &str, result: &str) -> String {
    format!("Result from child \"{name}\":\n\n{}", result.trim())
}

/// A child ended its turn without reporting a result.
pub fn child_stopped(name: &str, last_message: Option<&str>) -> String {
    let last = last_message.map(str::trim).filter(|m| !m.is_empty());
    match last {
        Some(m) => format!(
            "Child \"{name}\" stopped without reporting a result. Its last message:\n\n{m}\n\n\
             It is still open: reply with `mimir hub send` if it needs something."
        ),
        None => format!(
            "Child \"{name}\" stopped without reporting a result. It is still open: ask it with \
             `mimir hub send`, or tell the user to look at its terminal."
        ),
    }
}

/// A child's process ended while a result was expected.
pub fn child_exited(name: &str) -> String {
    format!(
        "Child \"{name}\" exited before reporting a result. Its files are untouched. The user can \
         restart it in mimir; or close it with `mimir hub close` and start a new one."
    )
}

/// The user closed a child while a result was expected.
pub fn child_closed(name: &str) -> String {
    format!(
        "The user closed child \"{name}\" before it reported a result. Its files are untouched."
    )
}

/// Sent to a hub agent that was mid-turn when the daemon stopped.
pub fn interrupted_prompt(role: HubRole) -> String {
    let tail = match role {
        HubRole::Orchestrator => {
            "Children were restarted too and carry on by themselves; `mimir hub list` shows them."
        }
        HubRole::Child => "Report with `mimir hub done` when the task is done, as before.",
    };
    format!(
        "mimir was restarted while you were working, which interrupted your last turn. Continue \
         where you left off (re-run any command or tool call that did not finish). {tail}"
    )
}

/// A batch of waiting messages as one prompt.
pub fn messages(msgs: &[HubMessage]) -> String {
    msgs.iter()
        .map(|m| {
            if m.from == "orchestrator" {
                format!("Message from the hub's orchestrator:\n\n{}", m.text)
            } else {
                m.text.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child(name: &str, closed: Option<u64>) -> HubChild {
        HubChild {
            id: format!("id-{name}"),
            name: name.into(),
            pane_id: format!("pane-{name}"),
            closed_at: closed,
            tokens: TokenTotals {
                output: 10,
                turns: 1,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn spawn(name: &str, task: &str) -> HubCmd {
        HubCmd::Spawn {
            name: name.into(),
            task: task.into(),
            worktree: false,
            model: None,
            effort: None,
        }
    }

    #[test]
    fn roles_ignore_closed_children() {
        let mut h = Hub::new("o".into());
        h.children = vec![child("a", None), child("b", Some(5))];
        assert_eq!(h.role_of("o"), Some(HubRole::Orchestrator));
        assert_eq!(h.role_of("pane-a"), Some(HubRole::Child));
        assert_eq!(h.role_of("pane-b"), None);
        assert_eq!(h.find_child("a").unwrap().id, "id-a");
        assert_eq!(h.find_child("id-a").unwrap().name, "a");
        let e = h.find_child("b").unwrap_err();
        assert!(e.contains("open: a"), "{e}");
    }

    #[test]
    fn check_roles() {
        use HubRole::*;
        let mut h = Hub::new("o".into());
        h.children.push(child("a", None));
        let status = HubCmd::Status {
            summary: Some("s".into()),
            threads: None,
        };
        let send = HubCmd::Send {
            child: "a".into(),
            text: "hi".into(),
        };
        let close = HubCmd::Close { child: "a".into() };
        for c in [spawn("n", "t"), send, close, status] {
            assert_eq!(check(&h, Orchestrator, &c), Ok(()), "{c:?}");
            assert!(check(&h, Child, &c).is_err(), "{c:?}");
        }
        let done = HubCmd::Done { result: "r".into() };
        assert!(check(&h, Orchestrator, &done).is_err());
        assert_eq!(check(&h, Child, &done), Ok(()));
        for r in [Orchestrator, Child] {
            assert_eq!(check(&h, r, &HubCmd::List), Ok(()));
            assert_eq!(check(&h, r, &HubCmd::Log { text: "x".into() }), Ok(()));
        }
    }

    #[test]
    fn check_rejects_bad_input() {
        let o = HubRole::Orchestrator;
        let mut h = Hub::new("o".into());
        h.children.push(child("Taken", None));
        h.children.push(child("old", Some(1)));
        assert!(check(&h, o, &spawn(" ", "t")).is_err());
        assert!(check(&h, o, &spawn("n", " \n")).is_err());
        assert!(check(&h, o, &spawn("a\nb", "t")).is_err());
        assert!(check(&h, o, &spawn("taken ", "t")).is_err());
        assert!(check(&h, o, &spawn("Orchestrator", "t")).is_err());
        // A closed child's name is free again.
        assert!(check(&h, o, &spawn("old", "t")).is_ok());
        let with = |model: Option<&str>, effort: Option<&str>| HubCmd::Spawn {
            name: "n".into(),
            task: "t".into(),
            worktree: true,
            model: model.map(Into::into),
            effort: effort.map(Into::into),
        };
        assert!(check(&h, o, &with(Some("gpt"), None)).is_err());
        assert!(check(&h, o, &with(None, Some("extreme"))).is_err());
        assert!(check(&h, o, &with(Some("Opus"), Some("max"))).is_ok());
        for cmd in [
            HubCmd::Send {
                child: "taken".into(),
                text: " ".into(),
            },
            HubCmd::Send {
                child: "nope".into(),
                text: "x".into(),
            },
            HubCmd::Close {
                child: "old".into(),
            },
            HubCmd::Status {
                summary: None,
                threads: None,
            },
            HubCmd::Log { text: "".into() },
        ] {
            assert!(check(&h, o, &cmd).is_err(), "{cmd:?}");
        }
        for i in 1..MAX_OPEN_CHILDREN {
            h.children.push(child(&format!("c{i}"), None));
        }
        let e = check(&h, o, &spawn("n", "t")).unwrap_err();
        assert!(e.contains("close one first"), "{e}");
    }

    #[test]
    fn trim_keeps_totals_and_recent_ones() {
        let mut h = Hub::new("o".into());
        for i in 0..CLOSED_CHILDREN_MAX as u64 + 5 {
            h.children.push(child(&format!("c{i}"), Some(i + 1)));
        }
        h.children.push(child("open", None));
        for i in 0..SUBAGENTS_MAX as u64 + 7 {
            h.subagents.push(Subagent {
                id: format!("a{i}"),
                pane_id: "o".into(),
                state: if i == 0 {
                    SubagentState::Running
                } else {
                    SubagentState::Finished
                },
                last_at: i,
                tokens: TokenTotals {
                    output: 1,
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        let total = |h: &Hub| {
            let mut t = h.retired_tokens.clone();
            h.children.iter().for_each(|c| t.add(&c.tokens));
            h.subagents.iter().for_each(|a| t.add(&a.tokens));
            t
        };
        let before = total(&h);
        h.trim();
        assert_eq!(total(&h), before);
        assert_eq!(h.children.len(), CLOSED_CHILDREN_MAX + 1);
        assert!(h.find_child("open").is_ok());
        assert!(!h.children.iter().any(|c| c.name == "c4"));
        assert!(h.children.iter().any(|c| c.name == "c5"));
        // The running one stays although it is the oldest.
        assert_eq!(h.subagents.len(), SUBAGENTS_MAX + 1);
        assert!(h.subagents.iter().any(|a| a.id == "a0"));
        assert_eq!(h.trimmed_subagents.len(), 6);
        h.trim();
        assert_eq!(total(&h), before);
    }

    #[test]
    fn log_is_capped() {
        let mut h = Hub::new("o".into());
        for i in 0..LOG_MAX + 3 {
            h.log("mimir", format!("{i}"), 1);
        }
        assert_eq!(h.log.len(), LOG_MAX);
        assert_eq!(h.log[0].text, "3");
    }

    #[test]
    fn prompts_name_the_commands() {
        let p = hub_system_prompt();
        for c in ["spawn --name", "send", "list", "close", "status --json -"] {
            assert!(p.contains(&format!("mimir hub {c}")), "{c}");
        }
        assert!(p.contains(r#"{"summary": "#), "{p}");
        assert!(child_system_prompt("x").contains("mimir hub done"));
        assert!(converted_prompt().contains("mimir hub status"));
        let m = |from: &str, text: &str| HubMessage {
            from: from.into(),
            text: text.into(),
            ..Default::default()
        };
        let s = messages(&[m("orchestrator", "one"), m("a", "two")]);
        assert!(s.starts_with("Message from the hub's orchestrator:\n\none"));
        assert!(s.ends_with("---\n\ntwo"));
    }
}
