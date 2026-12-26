//! Hub sessions: runs the children of a session's long-lived orchestrator and delivers
//! messages between them (`mimir_core::hub` has the data, the rules and the prompts).
//!
//! - `command` runs a `mimir hub` command, `make_hub` converts a normal session.
//! - Messages are only ever queued (`Hub::inbox`); `flush`, on the 500ms ticker, types them
//!   once the receiving agent is free and the user has no unsent text in its input box.
//! - A child that stops or exits without a result is reported to the orchestrator. Nothing
//!   here ends a hub: only the user's Archive does.

use super::server::{self, Inner, Shared, lock};
use super::subagents::{self, Scanner};
use super::{dlog, factory, notify, pty};
use crate::model::{AppState, Id, PaneKind, Session, Status, now_secs, slugify};
use crate::protocol::ServerMsg;
use mimir_core::factory::{effort_alias, model_alias};
use mimir_core::hub::{self as model, Hub, HubChild, HubCmd, HubMessage, HubRole, SubagentState};
use std::path::PathBuf;

/// The only agent whose launch takes role instructions and a first prompt.
const AGENT: &str = "claude";
/// Most characters of an agent's last message passed on to the orchestrator.
const LAST_MESSAGE_MAX: usize = 4_000;

/// `text` on one line, at most `max` characters.
fn one_line(text: &str, max: usize) -> String {
    clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), max)
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// Why `agent` can't run a hub, if it can't.
pub fn check_agent(agent: &str) -> Result<(), String> {
    if agent == AGENT {
        Ok(())
    } else {
        Err(format!(
            "a hub needs the claude agent: {agent} takes no role instructions from mimir"
        ))
    }
}

/// Tools a hub agent may use without a permission prompt.
pub const ALLOWED_TOOLS: &[&str] = &["Bash(mimir hub:*)"];

/// What a hub pane is launched with, on top of what a normal session's pane gets.
pub struct Launch {
    pub role: HubRole,
    pub session_id: Id,
    pub system_prompt: String,
    /// Children only: the orchestrator keeps the user's own settings.
    pub permission_mode: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

pub fn launch(g: &Inner, pane_id: &str) -> Option<Launch> {
    let (s, role) = g.state.hub_for_pane(pane_id)?;
    let child = s.hub.as_ref()?.child_by_pane(pane_id);
    Some(Launch {
        role,
        session_id: s.id.clone(),
        system_prompt: match child {
            Some(c) => model::child_system_prompt(&c.name),
            None => model::hub_system_prompt(),
        },
        permission_mode: child.map(|_| g.config.factory.worker_permission_mode.clone()),
        model: child.and_then(|c| c.model.clone()),
        effort: child.and_then(|c| c.effort.clone()),
    })
}

// ---- Commands ----

/// `ClientMsg::Hub`: run a command and reply with Notice or Error.
pub async fn command(shared: &Shared, cid: u64, pane_id: &str, cmd: HubCmd) {
    let res = match cmd {
        HubCmd::Spawn { .. } => spawn_child(shared, pane_id, cmd).await,
        cmd => apply(&mut lock(shared), pane_id, cmd),
    };
    reply(shared, cid, res);
}

fn reply(shared: &Shared, cid: u64, res: Result<String, String>) {
    let g = lock(shared);
    match res {
        Ok(msg) => g.send(cid, &ServerMsg::Notice(msg)),
        Err(e) => g.error(cid, e),
    }
}

/// The live hub a pane belongs to, if it may run `cmd` now.
fn checked<'a>(g: &'a Inner, pane_id: &str, cmd: &HubCmd) -> Result<&'a Session, String> {
    let (s, role) = g.state.hub_for_pane(pane_id).ok_or_else(|| {
        format!("pane {pane_id} is not a hub's orchestrator or one of its open children")
    })?;
    if s.archived {
        return Err("the hub is archived".into());
    }
    model::check(s.hub.as_ref().expect("a hub"), role, cmd)?;
    Ok(s)
}

/// Every command except Spawn.
fn apply(g: &mut Inner, pane_id: &str, cmd: HubCmd) -> Result<String, String> {
    let s = checked(g, pane_id, &cmd)?;
    let sid = s.id.clone();
    let now = now_secs();
    if let HubCmd::List = cmd {
        return Ok(list(s));
    }
    if let HubCmd::Close { child } = &cmd {
        let id = s
            .hub
            .as_ref()
            .expect("checked")
            .find_child(child)?
            .id
            .clone();
        return close_child(g, &sid, &id, "orchestrator");
    }
    let hub = g
        .state
        .session_mut(&sid)
        .and_then(|s| s.hub.as_mut())
        .expect("checked");
    let msg = match cmd {
        HubCmd::Send { child, text } => {
            let (id, name, pane) = {
                let c = hub.find_child(&child)?;
                (c.id.clone(), c.name.clone(), c.pane_id.clone())
            };
            hub.inbox.push(HubMessage {
                to_pane: pane,
                from: "orchestrator".into(),
                text: text.trim().to_string(),
                at: now,
            });
            if let Some(c) = hub.children.iter_mut().find(|c| c.id == id) {
                c.pending = true;
                c.finished_at = None;
            }
            hub.log(
                "orchestrator",
                format!("to {name}: {}", one_line(&text, 300)),
                now,
            );
            format!("queued for {name}; it gets the message as soon as it is free")
        }
        HubCmd::Status { summary, threads } => {
            if let Some(s) = summary {
                hub.summary = s.trim().to_string();
            }
            if let Some(t) = threads {
                hub.threads = t;
            }
            hub.status_at = now;
            "status updated".into()
        }
        HubCmd::Log { text } => {
            let who = hub.pane_name(pane_id);
            hub.log(who, text.trim(), now);
            "logged".into()
        }
        HubCmd::Done { result } => {
            child_done(hub, pane_id, &result, now);
            "result sent to the hub's orchestrator".into()
        }
        HubCmd::Spawn { .. } | HubCmd::List | HubCmd::Close { .. } => {
            unreachable!("handled above")
        }
    };
    g.changed();
    Ok(msg)
}

fn status_word(s: Status) -> &'static str {
    match s {
        Status::Working => "working",
        Status::Waiting => "waiting on the user",
        Status::Idle => "idle",
        Status::Exited => "exited",
    }
}

/// The open children as a plain text table.
fn list(s: &Session) -> String {
    let Some(hub) = &s.hub else {
        return String::new();
    };
    let mut rows = vec![["NAME", "ID", "STATUS", "RESULT", "FOLDER"].map(String::from)];
    for c in hub.open_children() {
        let pane = s.panes.iter().find(|p| p.id == c.pane_id);
        rows.push([
            c.name.clone(),
            c.id.clone(),
            status_word(pane.map_or(Status::Exited, |p| p.status)).into(),
            match (c.pending, c.result.is_empty()) {
                (true, _) => "pending",
                (false, false) => "reported",
                (false, true) => "-",
            }
            .into(),
            pane.map(|p| p.cwd.display().to_string())
                .unwrap_or_default(),
        ]);
    }
    if rows.len() == 1 {
        return "no open children".into();
    }
    let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    let w: Vec<usize> = (0..4).map(width).collect();
    rows.iter()
        .map(|r| {
            format!(
                "{:a$}  {:b$}  {:c$}  {:d$}  {}",
                r[0],
                r[1],
                r[2],
                r[3],
                r[4],
                a = w[0],
                b = w[1],
                c = w[2],
                d = w[3]
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `mimir hub spawn`: start a child, in its own worktree if asked.
async fn spawn_child(shared: &Shared, pane_id: &str, cmd: HubCmd) -> Result<String, String> {
    let HubCmd::Spawn {
        name,
        task,
        worktree,
        model: child_model,
        effort,
    } = cmd.clone()
    else {
        return Err("not a spawn command".into());
    };
    let name = name.trim().to_string();
    let project = {
        let g = lock(shared);
        let s = checked(&g, pane_id, &cmd)?;
        let mut p = g
            .state
            .project(&s.project_id)
            .cloned()
            .ok_or("the hub's project is missing")?;
        // A hub in its own worktree: children branch off its work, not the project folder's.
        p.path = s.cwd(&p);
        p
    };
    let wt = if worktree {
        if !project.path.join(".git").exists() {
            return Err(format!(
                "{} is not a git repository, so the child can't get a worktree",
                project.path.display()
            ));
        }
        // Slow: runs git without holding the lock.
        let wt = server::make_worktree(shared, &project, &slugify(&name), None)
            .await
            .map_err(|e| format!("could not create a worktree: {e:#}"))?;
        Some(wt)
    } else {
        None
    };
    let left = |e: String| match &wt {
        Some(w) => format!("{e} (its new worktree was left at {})", w.path.display()),
        None => e,
    };

    let mut g = lock(shared);
    let g = &mut *g;
    // Making the worktree took a while: the hub may have changed.
    let s = checked(g, pane_id, &cmd).map_err(left)?;
    let sid = s.id.clone();
    let parent = s
        .panes
        .iter()
        .find(|p| p.id == pane_id)
        .ok_or("the hub's orchestrator pane is missing")
        .map_err(|e| left(e.into()))?;
    let agent = match &parent.kind {
        PaneKind::Agent { agent, .. } => agent.clone(),
        PaneKind::Shell => AGENT.to_string(),
    };
    let cwd: PathBuf = wt
        .as_ref()
        .map_or_else(|| parent.cwd.clone(), |w| w.path.clone());
    let mut pane = server::new_agent_pane(&agent, cwd.clone());
    pane.title = name.clone();
    let child_pane = pane.id.clone();
    let now = now_secs();
    let child = HubChild {
        id: crate::model::new_id(),
        name: name.clone(),
        pane_id: child_pane.clone(),
        task: task.trim().to_string(),
        worktree: wt.clone(),
        model: child_model.as_deref().and_then(model_alias).map(Into::into),
        effort: effort.as_deref().and_then(effort_alias).map(Into::into),
        pending: true,
        started_at: now,
        ..Default::default()
    };
    let child_id = child.id.clone();
    let s = g.state.session_mut(&sid).expect("checked");
    s.panes.push(pane);
    s.hub.as_mut().expect("checked").children.push(child);
    g.factory
        .pending_prompts
        .insert(child_pane.clone(), task.trim().to_string());
    if let Err(e) = pty::spawn(shared, g, &child_pane) {
        g.factory.pending_prompts.remove(&child_pane);
        if let Some(s) = g.state.session_mut(&sid) {
            s.panes.retain(|p| p.id != child_pane);
            if let Some(h) = &mut s.hub {
                h.children.retain(|c| c.id != child_id);
            }
        }
        g.changed();
        return Err(left(format!("could not start the child: {e:#}")));
    }
    let place = match &wt {
        Some(w) => format!("in its own worktree {} on {}", w.path.display(), w.branch),
        None => format!("in {}", cwd.display()),
    };
    if let Some(h) = g.state.session_mut(&sid).and_then(|s| s.hub.as_mut()) {
        h.log(
            "orchestrator",
            format!("started child {name} {place}: {}", one_line(&task, 200)),
            now,
        );
    }
    dlog!("hub {sid}: started child {name} ({child_id}) {place}");
    g.changed();
    Ok(format!(
        "started child {name} (id {child_id}) {place}. Its result is typed into this session."
    ))
}

/// Close a child: stop its agent and remove its pane; its worktree and files stay. `who` is
/// shown in the log ("you" or "orchestrator").
pub fn close_child(
    g: &mut Inner,
    session_id: &str,
    child_id: &str,
    who: &str,
) -> Result<String, String> {
    let c = g
        .state
        .session(session_id)
        .and_then(|s| s.hub.as_ref())
        .ok_or("no such hub")?
        .open_children()
        .find(|c| c.id == child_id)
        .ok_or("that child is closed already")?
        .clone();
    let pane = c.pane_id.clone();
    g.kill_pane(&pane);
    g.factory.pending_prompts.remove(&pane);
    g.detach(&pane);
    let s = g.state.session_mut(session_id).expect("found above");
    let tokens = s
        .panes
        .iter()
        .find(|p| p.id == pane)
        .map(|p| p.token_totals())
        .unwrap_or_default();
    s.panes.retain(|p| p.id != pane);
    let hub = s.hub.as_mut().expect("found above");
    let now = now_secs();
    hub.inbox.retain(|m| m.to_pane != pane);
    for a in hub.subagents.iter_mut().filter(|a| a.pane_id == pane) {
        if a.state == SubagentState::Running {
            a.state = SubagentState::Stopped;
        }
    }
    if let Some(child) = hub.children.iter_mut().find(|x| x.id == c.id) {
        child.tokens = tokens;
        child.closed_at = Some(now);
        child.finished_at.get_or_insert(now);
        child.pending = false;
        child.doing.clear();
    }
    if c.pending && who != "orchestrator" {
        tell_orchestrator(hub, &c.name, model::child_closed(&c.name), now);
    }
    let kept = match &c.worktree {
        Some(w) => format!(
            "; its worktree stays at {} (branch {})",
            w.path.display(),
            w.branch
        ),
        None => String::new(),
    };
    hub.log(who, format!("closed child {}{kept}", c.name), now);
    hub.trim();
    s.sample_hub_tokens(now);
    g.changed();
    Ok(format!("closed {}{kept}", c.name))
}

/// `ClientMsg::ClosePane` on a pane of a hub. None: not a hub's pane, close it as usual.
pub fn close_pane(g: &mut Inner, pane_id: &str) -> Option<Result<String, String>> {
    let s = g
        .state
        .sessions
        .iter_mut()
        .find(|s| s.hub.is_some() && s.panes.iter().any(|p| p.id == pane_id))?;
    let hub = s.hub.as_mut()?;
    match hub.role_of(pane_id) {
        Some(HubRole::Orchestrator) => Some(Err(
            "a hub can't run without its orchestrator; archive the session instead".into(),
        )),
        Some(HubRole::Child) => {
            let id = hub.child_by_pane(pane_id)?.id.clone();
            let sid = s.id.clone();
            Some(close_child(g, &sid, &id, "you"))
        }
        // Another pane of the session: its tokens still count.
        None => {
            if let Some(p) = s.panes.iter().find(|p| p.id == pane_id) {
                hub.retired_tokens.add(&p.token_totals());
            }
            None
        }
    }
}

/// The user archived the hub: nothing is expected any more. Undelivered messages stay, in
/// case it is unarchived.
pub fn archived(hub: &mut Hub, now: u64) {
    for c in hub.children.iter_mut().filter(|c| c.pending) {
        c.pending = false;
        c.finished_at = Some(now);
    }
    for a in &mut hub.subagents {
        if a.state == SubagentState::Running {
            a.state = SubagentState::Stopped;
        }
    }
}

// ---- Converting a session ----

/// Why this session can't become a hub with the agent in `pane_id`, if it can't.
fn check_convert(state: &AppState, session_id: &str, pane_id: &str) -> Result<(), String> {
    let s = state.session(session_id).ok_or("no such session")?;
    if s.archived {
        return Err("the session is archived".into());
    }
    if s.run_id.is_some() {
        return Err("a builder session can't become a hub".into());
    }
    if s.hub.is_some() {
        return Err("this session is a hub already".into());
    }
    let p = s
        .panes
        .iter()
        .find(|p| p.id == pane_id)
        .ok_or("that pane is not part of the session")?;
    let PaneKind::Agent {
        agent,
        agent_session_id,
    } = &p.kind
    else {
        return Err("pick an agent pane: a shell can't run a hub".into());
    };
    check_agent(agent)?;
    if agent_session_id.as_deref().is_none_or(str::is_empty) {
        return Err("the agent has no conversation to resume yet; send it a message first".into());
    }
    match p.status {
        Status::Working => Err("the agent is working; wait until its turn is over".into()),
        Status::Waiting => Err("the agent is waiting for an answer; answer it first".into()),
        Status::Idle | Status::Exited => Ok(()),
    }
}

fn check_convert_now(g: &Inner, session_id: &str, pane_id: &str) -> Result<(), String> {
    check_convert(&g.state, session_id, pane_id)?;
    if factory::pane_busy(g, pane_id) {
        return Err("the agent is still starting or has a prompt on its way; try again".into());
    }
    Ok(())
}

/// `ClientMsg::MakeHub`: turn a normal session into a hub. Its agent restarts with the hub's
/// instructions and resumes the same conversation; everything else stays as it is.
pub async fn make_hub(shared: &Shared, cid: u64, session_id: &str, pane_id: &str) {
    let res = convert(shared, session_id, pane_id).await;
    reply(shared, cid, res);
}

async fn convert(shared: &Shared, session_id: &str, pane_id: &str) -> Result<String, String> {
    let sources = {
        let g = lock(shared);
        check_convert_now(&g, session_id, pane_id)?;
        subagents::sources(&g, session_id, |p| p == pane_id)
    };
    let found = tokio::task::spawn_blocking(move || {
        Scanner::default().scan(&sources, &[], &[], now_secs())
    })
    .await
    .map_err(|e| e.to_string())?;
    let running = found
        .iter()
        .filter(|a| a.state == SubagentState::Running)
        .count();
    if running > 0 {
        return Err(format!(
            "the agent has {running} subagent(s) running, which a restart would stop; wait until \
             they are done"
        ));
    }

    let mut g = lock(shared);
    let g = &mut *g;
    check_convert_now(g, session_id, pane_id)?;
    let s = g.state.session_mut(session_id).expect("checked");
    let title = s.title.clone();
    let mut hub = Hub::new(pane_id.to_string());
    hub.log("you", "turned this session into a hub", now_secs());
    s.hub = Some(hub);
    s.sample_hub_tokens(now_secs());
    g.factory
        .pending_prompts
        .insert(pane_id.to_string(), model::converted_prompt());
    let res = pty::spawn(shared, g, pane_id);
    if res.is_err() {
        g.factory.pending_prompts.remove(pane_id);
        if let Some(s) = g.state.session_mut(session_id) {
            s.hub = None;
        }
    }
    g.changed();
    match res {
        Ok(()) => {
            dlog!("session {session_id} is now a hub");
            Ok(format!("\"{title}\" is now a hub"))
        }
        Err(e) => Err(format!("could not restart the agent as a hub: {e:#}")),
    }
}

// ---- Results and messages ----

fn tell_orchestrator(hub: &mut Hub, from: &str, text: String, now: u64) {
    hub.inbox.push(HubMessage {
        to_pane: hub.orchestrator_pane.clone(),
        from: from.to_string(),
        text,
        at: now,
    });
}

/// Whether a message for this pane is still waiting to be typed.
fn has_mail(hub: &Hub, pane_id: &str) -> bool {
    hub.inbox.iter().any(|m| m.to_pane == pane_id)
}

/// A child reported a result. A follow-up it hasn't seen yet is still pending after that.
fn child_done(hub: &mut Hub, pane_id: &str, result: &str, now: u64) {
    let more = has_mail(hub, pane_id);
    let Some(c) = hub.child_by_pane_mut(pane_id) else {
        return;
    };
    c.result = result.trim().to_string();
    c.pending = more;
    c.finished_at = (!more).then_some(now);
    let name = c.name.clone();
    tell_orchestrator(hub, &name, model::child_result(&name, result), now);
    hub.log(name, format!("result: {}", one_line(result, 300)), now);
}

/// A child's turn ended (`exited`: its process did) without `mimir hub done`: tell the
/// orchestrator, if it was waiting for a result. A turn that ended before the child saw its
/// latest message says nothing about that message. Returns whether anything changed.
fn child_ended(
    hub: &mut Hub,
    pane_id: &str,
    exited: bool,
    last_message: Option<&str>,
    now: u64,
) -> bool {
    let mail = has_mail(hub, pane_id);
    let Some(c) = hub.child_by_pane_mut(pane_id) else {
        return false;
    };
    if !c.pending || (mail && !exited) {
        return false;
    }
    c.pending = false;
    c.finished_at = Some(now);
    let name = c.name.clone();
    let (text, note) = if exited {
        (
            model::child_exited(&name),
            "exited without a result".to_string(),
        )
    } else {
        let last = last_message.map(|m| clip(m, LAST_MESSAGE_MAX));
        let note = match &last {
            Some(m) => format!("stopped without a result: {}", one_line(m, 200)),
            None => "stopped without a result".to_string(),
        };
        (model::child_stopped(&name, last.as_deref()), note)
    };
    tell_orchestrator(hub, &name, text, now);
    hub.log(name, note, now);
    true
}

/// A hub pane's process ended by itself. Called from a plain thread, so this only queues.
pub fn on_exit(g: &mut Inner, pane_id: &str) {
    let now = now_secs();
    let Some((s, _)) = g.state.find_pane_mut(pane_id) else {
        return;
    };
    let Some(hub) = &mut s.hub else { return };
    if hub.role_of(pane_id).is_none() {
        return;
    }
    if !child_ended(hub, pane_id, true, None, now) {
        let who = hub.pane_name(pane_id);
        hub.log(who, "exited", now);
    }
    g.changed();
}

/// The panes with waiting messages that can take them now.
fn due(hub: &Hub, free: impl Fn(&str) -> bool) -> Vec<Id> {
    let mut out: Vec<Id> = Vec::new();
    for m in &hub.inbox {
        if !out.contains(&m.to_pane) && free(&m.to_pane) {
            out.push(m.to_pane.clone());
        }
    }
    out
}

/// Take all waiting messages of a pane as one prompt.
fn take_batch(hub: &mut Hub, pane_id: &str) -> String {
    let (batch, rest) = std::mem::take(&mut hub.inbox)
        .into_iter()
        .partition::<Vec<_>, _>(|m| m.to_pane == pane_id);
    hub.inbox = rest;
    if let Some(c) = hub.child_by_pane_mut(pane_id) {
        c.pending = true;
        c.finished_at = None;
    }
    model::messages(&batch)
}

/// Whether mimir may type into a hub pane now: its agent is up and at an empty input box. A
/// dead pane's messages wait until it is restarted.
fn can_type(g: &Inner, pane_id: &str) -> bool {
    g.panes
        .get(pane_id)
        .is_some_and(|rt| rt.alive && rt.input.is_some() && !rt.draft)
        && !factory::pane_busy(g, pane_id)
}

/// Deliver waiting messages (on the ticker).
pub fn flush(g: &mut Inner) {
    let work: Vec<(Id, Vec<Id>)> = g
        .state
        .sessions
        .iter()
        .filter(|s| !s.archived)
        .filter_map(|s| {
            let hub = s.hub.as_ref().filter(|h| !h.inbox.is_empty())?;
            let panes = due(hub, |p| can_type(g, p));
            (!panes.is_empty()).then(|| (s.id.clone(), panes))
        })
        .collect();
    if work.is_empty() {
        return;
    }
    for (sid, panes) in work {
        for pane in panes {
            let Some(rt) = g.panes.get_mut(&pane) else {
                continue;
            };
            let Some(tx) = rt.input.clone() else { continue };
            let Some(hub) = g.state.session_mut(&sid).and_then(|s| s.hub.as_mut()) else {
                continue;
            };
            rt.await_hook();
            factory::type_prompt(tx, &take_batch(hub, &pane));
        }
    }
    g.changed();
}

/// Whether the input box of an agent holds unsent text after the user sent it `data`.
/// Printable text and pastes start a draft; Enter, ctrl-c and ctrl-u end it; other keys
/// and terminal reports (arrows, mouse, focus) leave it as it was.
pub fn draft_after(prev: bool, data: &[u8]) -> bool {
    const PASTE: &[u8] = b"\x1b[200~";
    const PASTE_END: &[u8] = b"\x1b[201~";
    let mut draft = prev;
    let mut i = 0;
    while i < data.len() {
        let rest = &data[i..];
        if rest.starts_with(PASTE) || rest.starts_with(PASTE_END) {
            draft = true;
            // Line ends inside a paste don't submit it. One without an end goes on in the
            // next message.
            let end = rest
                .windows(PASTE_END.len())
                .position(|w| w == PASTE_END)
                .map_or(rest.len(), |p| p + PASTE_END.len());
            i += end;
            continue;
        }
        match data[i] {
            0x1b => i += escape_len(rest),
            b'\r' | 0x03 | 0x15 => {
                draft = false;
                i += 1;
            }
            b if b >= 0x20 && b != 0x7f => {
                draft = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    draft
}

/// Length of the escape sequence `s` starts with.
fn escape_len(s: &[u8]) -> usize {
    match s.get(1) {
        // X10 mouse report: three raw bytes follow.
        Some(b'[') if s.get(2) == Some(&b'M') => s.len().min(6),
        Some(b'[') => s[2..]
            .iter()
            .position(|b| (0x40..=0x7e).contains(b))
            .map_or(s.len(), |p| p + 3),
        Some(b'O') => s.len().min(3),
        // Another sequence follows a lone Esc.
        Some(0x1b) | None => 1,
        // Alt + key.
        Some(_) => 2,
    }
}

// ---- Hooks and restarts ----

/// What an agent hook said, after the pane's own status was updated.
pub struct HookInfo {
    /// It came from a built-in subagent of the pane's agent.
    pub from_subagent: bool,
    pub idle: bool,
    pub needs_input: bool,
    pub last_message: Option<String>,
    /// The notification a normal session would raise.
    pub notify: Option<String>,
    /// The tool call that starts now.
    pub doing: Option<String>,
}

/// The desktop notification for a hub pane. Children never raise "finished" (their result
/// goes to the orchestrator), and the orchestrator only when nothing is on its way to it.
fn notification(hub: &Hub, pane_id: &str, info: &HookInfo) -> Option<String> {
    let body = info.notify.as_ref()?;
    let child = hub.child_by_pane(pane_id);
    if info.needs_input {
        return Some(match child {
            Some(c) => format!("child {} needs input", c.name),
            None => body.clone(),
        });
    }
    let quiet = hub.open_children().any(|c| c.pending) || !hub.inbox.is_empty();
    (child.is_none() && !quiet).then(|| body.clone())
}

pub fn after_hook(g: &mut Inner, pane_id: &str, info: HookInfo) {
    let now = now_secs();
    let mut changed = false;
    let Some((s, _)) = g.state.find_pane_mut(pane_id) else {
        return;
    };
    let title = s.title.clone();
    let Some(hub) = &mut s.hub else { return };
    if !info.from_subagent {
        if let Some(doing) = &info.doing {
            match hub.child_by_pane_mut(pane_id) {
                Some(c) => (c.doing, c.doing_at) = (doing.clone(), now),
                None => (hub.doing, hub.doing_at) = (doing.clone(), now),
            }
            changed = true;
        }
        if info.idle {
            changed |= child_ended(hub, pane_id, false, info.last_message.as_deref(), now);
        }
    }
    let body = notification(hub, pane_id, &info);
    if changed {
        g.changed();
    }
    if let Some(body) = body
        && g.config.notifications
        && !factory::watching_pane(g, pane_id)
    {
        notify::desktop(format!("mimir: {title}"), body);
    }
}

/// The prompt a child gets when it is started again while the orchestrator still waits for
/// its result: the task itself if its conversation never began.
pub fn restart_child_prompt(state: &AppState, pane_id: &str) -> Option<String> {
    let hub = state.hub_for_pane(pane_id)?.0.hub.as_ref()?;
    let c = hub.child_by_pane(pane_id).filter(|c| c.pending)?;
    let started = matches!(&state.find_pane(pane_id)?.kind,
        PaneKind::Agent { agent_session_id: Some(id), .. } if !id.is_empty());
    if !started {
        return Some(c.task.clone());
    }
    // A message it hasn't seen yet will get it going.
    (!has_mail(hub, pane_id)).then(|| model::interrupted_prompt(HubRole::Child))
}

/// Prompts for the hub agents that were mid-turn when the daemon stopped (see
/// `factory::interrupted_panes`). `state` has the saved statuses.
pub fn interrupted(state: &AppState) -> Vec<(Id, String)> {
    state
        .sessions
        .iter()
        .filter(|s| !s.archived)
        .filter_map(|s| Some((s, s.hub.as_ref()?)))
        .flat_map(|(s, hub)| {
            s.panes.iter().filter_map(|p| {
                let role = hub.role_of(&p.id)?;
                if let Some(prompt) = restart_child_prompt(state, &p.id) {
                    return Some((p.id.clone(), prompt));
                }
                let busy = matches!(p.status, Status::Working | Status::Waiting);
                let resumes = matches!(&p.kind,
                    PaneKind::Agent { agent_session_id: Some(id), .. } if !id.is_empty());
                (busy && resumes).then(|| (p.id.clone(), model::interrupted_prompt(role)))
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Pane, Worktree};
    use mimir_core::usage::TokenTotals;

    fn tok(output: u64) -> TokenTotals {
        TokenTotals {
            output,
            turns: 1,
            ..Default::default()
        }
    }

    fn pane(id: &str, title: &str) -> Pane {
        let mut p = server::new_agent_pane("claude", "/w".into());
        p.id = id.into();
        p.title = title.into();
        p.kind = PaneKind::Agent {
            agent: "claude".into(),
            agent_session_id: Some(format!("conv-{id}")),
        };
        p.tokens.insert(format!("/t/{id}.jsonl"), tok(100));
        p
    }

    fn child(name: &str, pending: bool) -> HubChild {
        HubChild {
            id: format!("id-{name}"),
            name: name.into(),
            pane_id: format!("pane-{name}"),
            task: "do it".into(),
            pending,
            ..Default::default()
        }
    }

    /// A hub "s" with orchestrator pane "o" and the children a (pending) and b (not).
    fn state() -> AppState {
        let mut hub = Hub::new("o".into());
        hub.children = vec![child("a", true), child("b", false)];
        let mut st = AppState::default();
        st.sessions.push(Session {
            id: "s".into(),
            project_id: "p".into(),
            title: "Electronics".into(),
            worktree: None,
            panes: vec![
                pane("o", "claude"),
                pane("pane-a", "a"),
                pane("pane-b", "b"),
            ],
            created_at: 0,
            archived: false,
            run_id: None,
            hub: Some(hub),
        });
        st
    }

    fn hub(g: &Inner) -> &Hub {
        g.state.sessions[0].hub.as_ref().unwrap()
    }

    #[test]
    fn drafts() {
        for (prev, data, want) in [
            (false, "h", true),
            (false, "hello\r", false),
            (true, "\r", false),
            (true, "\x03", false),
            (true, "\x15", false),
            (false, "å", true),
            // Pastes: a line end inside doesn't submit; the Enter after does.
            (false, "\x1b[200~a\rb\x1b[201~", true),
            (false, "\x1b[200~a\rb\x1b[201~\r", false),
            (false, "\x1b[200~a\r", true),
            // Arrows, mouse (SGR and X10), focus, Esc, SS3 and alt keys leave it alone.
            (false, "\x1b[A\x1b[<0;12;5M\x1b[I\x1b[O\x1bOP\x1b", false),
            (false, "\x1b[M !!", false),
            (true, "\x1b[A\x1b[<0;12;5m\x1b[I", true),
            (true, "\x1b", true),
            (false, "\x1bb", false),
            (true, "\x1b\r", true),
            (true, "\x7f", true),
            (false, "\t", false),
            (true, "", true),
        ] {
            assert_eq!(draft_after(prev, data.as_bytes()), want, "{prev} {data:?}");
        }
    }

    #[test]
    fn flush_picks_free_panes_and_batches() {
        let mut h = Hub::new("o".into());
        h.children = vec![child("a", false), child("b", false)];
        for (to, text) in [("o", "1"), ("pane-a", "2"), ("o", "3"), ("pane-b", "4")] {
            h.inbox.push(HubMessage {
                to_pane: to.into(),
                from: "x".into(),
                text: text.into(),
                at: 0,
            });
        }
        assert_eq!(due(&h, |_| true), ["o", "pane-a", "pane-b"]);
        assert_eq!(due(&h, |p| p != "o"), ["pane-a", "pane-b"]);
        assert!(due(&h, |_| false).is_empty());
        assert_eq!(take_batch(&mut h, "o"), "1\n\n---\n\n3");
        assert_eq!(h.inbox.len(), 2);
        // A delivered message makes the child pending again.
        assert!(!h.children[0].pending);
        take_batch(&mut h, "pane-a");
        assert!(h.children[0].pending && !h.children[1].pending);
    }

    #[tokio::test]
    async fn typing_waits_for_a_free_agent_without_a_draft() {
        let (mut g, _rx) = Inner::for_test(state());
        let (rt, typed) = pty::PaneRt::for_test();
        g.panes.insert("o".into(), rt);
        apply(
            &mut g,
            "pane-a",
            HubCmd::Done {
                result: "all good".into(),
            },
        )
        .unwrap();
        fn set(g: &mut Inner, f: impl Fn(&mut pty::PaneRt)) {
            f(g.panes.get_mut("o").unwrap());
        }
        // Draft, not ready, working and dead all hold it back.
        set(&mut g, |rt| rt.draft = true);
        flush(&mut g);
        set(&mut g, |rt| (rt.draft, rt.ready) = (false, false));
        flush(&mut g);
        set(&mut g, |rt| rt.ready = true);
        g.state.sessions[0].panes[0].status = Status::Working;
        flush(&mut g);
        g.state.sessions[0].panes[0].status = Status::Idle;
        set(&mut g, |rt| rt.alive = false);
        flush(&mut g);
        set(&mut g, |rt| rt.alive = true);
        g.state.sessions[0].archived = true;
        flush(&mut g);
        g.state.sessions[0].archived = false;
        assert_eq!(hub(&g).inbox.len(), 1);
        assert!(typed.try_recv().is_err());

        flush(&mut g);
        assert!(hub(&g).inbox.is_empty());
        let text = String::from_utf8(typed.try_recv().unwrap()).unwrap();
        assert!(
            text.contains("Result from child \"a\":\n\nall good"),
            "{text}"
        );
        // The next one waits until the agent has reported this one.
        assert!(!g.panes["o"].ready);
    }

    #[test]
    fn results_and_fallbacks() {
        let mut h = state().sessions[0].hub.clone().unwrap();
        // The user chats with b, which nobody waits for: silence.
        assert!(!child_ended(&mut h, "pane-b", false, Some("hi"), 1));
        assert!(!child_ended(&mut h, "pane-b", true, None, 1));
        assert!(!child_ended(&mut h, "o", false, None, 1));
        assert!(h.inbox.is_empty());
        // a stops without a result: told once.
        assert!(child_ended(&mut h, "pane-a", false, Some("which one?"), 2));
        assert!(!child_ended(&mut h, "pane-a", false, Some("again"), 3));
        assert_eq!(h.inbox.len(), 1);
        assert!(h.inbox[0].text.contains("which one?"));
        assert_eq!(h.inbox[0].to_pane, "o");
        assert_eq!(h.children[0].finished_at, Some(2));

        // A result, then the end of that turn: only the result.
        h.children[0].pending = true;
        child_done(&mut h, "pane-a", " fixed \n", 4);
        assert_eq!(h.children[0].result, "fixed");
        assert!(!h.children[0].pending);
        assert!(!child_ended(&mut h, "pane-a", false, None, 5));
        assert_eq!(h.inbox.len(), 2);

        // Exits while pending.
        h.children[0].pending = true;
        assert!(child_ended(&mut h, "pane-a", true, None, 6));
        assert!(h.inbox[2].text.contains("exited before"));
        assert_eq!(h.children.len(), 2);
    }

    #[test]
    fn a_waiting_follow_up_keeps_the_child_pending() {
        let (mut g, _rx) = Inner::for_test(state());
        let send = HubCmd::Send {
            child: "a".into(),
            text: "and this".into(),
        };
        apply(&mut g, "o", send).unwrap();
        let h = g.state.sessions[0].hub.as_mut().unwrap();
        // The earlier turn ends, and reports, before the follow-up was typed.
        assert!(!child_ended(h, "pane-a", false, None, 1));
        child_done(h, "pane-a", "first", 2);
        assert!(h.children[0].pending);
        assert_eq!(h.children[0].finished_at, None);
        assert_eq!(due(h, |_| true), ["pane-a", "o"]);
    }

    #[test]
    fn commands_check_the_role_and_session() {
        let (mut g, _rx) = Inner::for_test(state());
        let log = |t: &str| HubCmd::Log { text: t.into() };
        assert!(apply(&mut g, "nope", log("x")).is_err());
        assert!(apply(&mut g, "pane-a", HubCmd::Close { child: "b".into() }).is_err());
        apply(&mut g, "pane-b", log("hello")).unwrap();
        assert_eq!(hub(&g).log.last().unwrap().who, "b");
        let table = apply(&mut g, "o", HubCmd::List).unwrap();
        assert!(table.lines().nth(1).unwrap().starts_with("a "), "{table}");
        assert!(table.contains("pending") && table.contains("/w"));
        let status = |summary: Option<&str>, threads| HubCmd::Status {
            summary: summary.map(Into::into),
            threads,
        };
        let thread = model::HubThread::default();
        apply(&mut g, "o", status(Some("fine"), Some(vec![thread]))).unwrap();
        apply(&mut g, "o", status(Some("better"), None)).unwrap();
        assert_eq!(hub(&g).summary, "better");
        assert_eq!(hub(&g).threads.len(), 1);
        g.state.sessions[0].archived = true;
        assert!(
            apply(&mut g, "o", log("x"))
                .unwrap_err()
                .contains("archived")
        );
    }

    #[test]
    fn closing_keeps_tokens_and_worktree() {
        let mut st = state();
        let dir = std::env::temp_dir().join(format!("mimir-hub-{}", crate::model::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        st.sessions[0].hub.as_mut().unwrap().children[0].worktree = Some(Worktree {
            path: dir.clone(),
            branch: "mimir/a".into(),
            created_branch: true,
        });
        let (mut g, _rx) = Inner::for_test(st);
        let before = g.state.sessions[0].hub_tokens();
        let send = HubCmd::Send {
            child: "a".into(),
            text: "more".into(),
        };
        apply(&mut g, "o", send).unwrap();
        let msg = apply(&mut g, "o", HubCmd::Close { child: "a".into() }).unwrap();
        assert!(
            msg.contains(dir.to_str().unwrap()) && msg.contains("mimir/a"),
            "{msg}"
        );
        assert!(dir.is_dir());
        assert_eq!(g.state.sessions[0].hub_tokens(), before);
        assert_eq!(g.state.sessions[0].panes.len(), 2);
        // Its messages are gone, and the orchestrator isn't told what it did itself.
        assert!(hub(&g).inbox.is_empty());
        assert!(hub(&g).children[0].closed_at.is_some());
        assert!(close_child(&mut g, "s", "id-a", "you").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_panes_of_a_hub() {
        let (mut g, _rx) = Inner::for_test(state());
        let e = close_pane(&mut g, "o").unwrap().unwrap_err();
        assert!(e.contains("archive the session instead"), "{e}");
        assert_eq!(g.state.sessions[0].panes.len(), 3);
        // The user closes the pending child's pane: the orchestrator hears about it.
        close_pane(&mut g, "pane-a").unwrap().unwrap();
        assert!(hub(&g).inbox[0].text.contains("The user closed child"));
        // Another pane closes as usual; its tokens stay counted.
        g.state.sessions[0].panes.push(pane("x", "extra"));
        let before = g.state.sessions[0].hub_tokens();
        assert!(close_pane(&mut g, "x").is_none());
        g.state.sessions[0].panes.retain(|p| p.id != "x");
        assert_eq!(g.state.sessions[0].hub_tokens(), before);
        // Not a hub: none of our business.
        g.state.sessions[0].hub = None;
        assert!(close_pane(&mut g, "o").is_none());
    }

    #[test]
    fn convert_refusals() {
        let mut st = state();
        st.sessions[0].hub = None;
        let ok = |st: &AppState, pane: &str| check_convert(st, "s", pane);
        assert_eq!(ok(&st, "o"), Ok(()));
        assert!(check_convert(&st, "nope", "o").is_err());
        assert!(ok(&st, "nope").is_err());
        type Change = fn(&mut Session);
        let cases: [(&str, Change); 9] = [
            ("archived", |s| s.archived = true),
            ("builder", |s| s.run_id = Some("r".into())),
            ("already", |s| s.hub = Some(Hub::new("o".into()))),
            ("shell", |s| s.panes[0].kind = PaneKind::Shell),
            ("no conversation", |s| {
                s.panes[0].kind = PaneKind::Agent {
                    agent: "claude".into(),
                    agent_session_id: None,
                }
            }),
            ("needs the claude agent", |s| {
                s.panes[0].kind = PaneKind::Agent {
                    agent: "agy".into(),
                    agent_session_id: Some("x".into()),
                }
            }),
            ("working", |s| s.panes[0].status = Status::Working),
            ("waiting", |s| s.panes[0].status = Status::Waiting),
            ("", |s| s.panes[0].status = Status::Exited),
        ];
        for (want, change) in cases {
            let mut st = st.clone();
            change(&mut st.sessions[0]);
            match ok(&st, "o") {
                Ok(()) => assert_eq!(want, "", "expected a refusal"),
                Err(e) => assert!(!want.is_empty() && e.contains(want), "{want}: {e}"),
            }
        }
        // A prompt on its way.
        let (mut g, _rx) = Inner::for_test(st);
        assert_eq!(check_convert_now(&g, "s", "o"), Ok(()));
        g.factory.pending_prompts.insert("o".into(), "x".into());
        assert!(check_convert_now(&g, "s", "o").is_err());
    }

    #[test]
    fn launches_by_role() {
        let mut st = state();
        let c = &mut st.sessions[0].hub.as_mut().unwrap().children[0];
        (c.model, c.effort) = (Some("haiku".into()), Some("low".into()));
        st.sessions[0].panes.push(pane("x", "extra"));
        let (g, _rx) = Inner::for_test(st);
        let o = launch(&g, "o").unwrap();
        assert_eq!(o.role, HubRole::Orchestrator);
        assert_eq!((o.permission_mode, o.model, o.effort), (None, None, None));
        let a = launch(&g, "pane-a").unwrap();
        assert_eq!(a.role, HubRole::Child);
        assert!(a.system_prompt.contains("\"a\""));
        assert_eq!(
            a.permission_mode.as_deref(),
            Some(g.config.factory.worker_permission_mode.as_str())
        );
        assert_eq!(a.model.as_deref(), Some("haiku"));
        assert!(launch(&g, "x").is_none());
    }

    #[test]
    fn restarts_resume_unfinished_work() {
        let mut st = state();
        st.sessions[0].panes[0].status = Status::Working;
        let ids =
            |st: &AppState| -> Vec<Id> { interrupted(st).into_iter().map(|(id, _)| id).collect() };
        // The working orchestrator and the pending child, not the idle one.
        assert_eq!(ids(&st), ["o", "pane-a"]);
        // A child whose conversation never began gets its task again.
        st.sessions[0].panes[1].kind = PaneKind::Agent {
            agent: "claude".into(),
            agent_session_id: None,
        };
        assert_eq!(
            interrupted(&st)[1],
            ("pane-a".to_string(), "do it".to_string())
        );
        assert_eq!(restart_child_prompt(&st, "pane-b"), None);
        st.sessions[0].archived = true;
        assert!(ids(&st).is_empty());
        // Run panes' own rule doesn't pick up hub panes.
        st.sessions[0].archived = false;
        assert!(factory::interrupted_panes(&st).is_empty());
    }

    #[test]
    fn notifications() {
        let mut h = state().sessions[0].hub.clone().unwrap();
        let info = |needs_input| HookInfo {
            from_subagent: false,
            idle: !needs_input,
            needs_input,
            last_message: None,
            notify: Some("Electronics: finished".into()),
            doing: None,
        };
        // a is pending: the orchestrator ending its turn isn't news. Needing input is.
        assert_eq!(notification(&h, "o", &info(false)), None);
        assert!(notification(&h, "o", &info(true)).is_some());
        assert_eq!(notification(&h, "pane-b", &info(false)), None);
        assert_eq!(
            notification(&h, "pane-b", &info(true)).as_deref(),
            Some("child b needs input")
        );
        h.children[0].pending = false;
        assert!(notification(&h, "o", &info(false)).is_some());
        tell_orchestrator(&mut h, "a", "x".into(), 1);
        assert_eq!(notification(&h, "o", &info(false)), None);
    }

    #[test]
    fn subagent_hooks_dont_move_the_orchestrator() {
        use serde_json::json;
        let (g, _rx) = Inner::for_test(state());
        let shared: Shared = std::sync::Arc::new(std::sync::Mutex::new(g));
        let hook = |event: &str, tool: &str, agent: Option<&str>| {
            let mut v = json!({"session_id": "conv-o", "hook_event_name": event,
                "tool_name": tool, "tool_input": {"command": "ls"}});
            if let Some(a) = agent {
                v["agent_id"] = json!(a);
            }
            server::on_hook(&shared, "claude", "o", &v);
            let g = lock(&shared);
            (g.state.sessions[0].panes[0].status, hub(&g).doing.clone())
        };
        assert_eq!(
            hook("PreToolUse", "Bash", Some("a1")),
            (Status::Idle, String::new())
        );
        assert_eq!(
            hook("PreToolUse", "Bash", None),
            (Status::Working, "$ ls".into())
        );
        assert_eq!(hook("Stop", "", None).0, Status::Idle);
        // The same payload in a normal session still counts.
        lock(&shared).state.sessions[0].hub = None;
        let v = json!({"session_id": "conv-o", "hook_event_name": "PreToolUse",
            "tool_name": "Bash", "agent_id": "a1", "tool_input": {"command": "ls"}});
        server::on_hook(&shared, "claude", "o", &v);
        assert_eq!(
            lock(&shared).state.sessions[0].panes[0].status,
            Status::Working
        );
    }
}
