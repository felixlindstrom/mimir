//! Shared daemon state, the socket accept loop and protocol handlers.

use super::factory::{self, FactoryRt};
use super::pty::{self, PaneRt, guard};
use super::{dlog, hub, notify, store, subagents, usage, worktree};
use crate::agents::{self, AgentEvent};
use crate::config::{Config, Paths};
use crate::model::{
    AppState, Id, Pane, PaneKind, Project, Session, Status, Worktree, keyword_slug, new_id,
    now_secs,
};
use crate::protocol::{ClientMsg, NewPane, ReviewTool, ServerMsg, decode, encode};
use crate::state_machine;
use mimir_core::factory::engine::Event;
use mimir_core::factory::{AskKind, Run, Target, prompts};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// Seconds of output silence after which an un-hooked pane goes Working → Idle.
const IDLE_AFTER: Duration = Duration::from_secs(3);
const SAVE_DEBOUNCE: Duration = Duration::from_millis(200);
/// How often plan usage is fetched in the background.
const USAGE_EVERY: Duration = Duration::from_secs(5 * 60);
/// `RefreshUsage` is ignored when the last fetch attempt was more recent than this.
const USAGE_MIN_GAP: Duration = Duration::from_secs(30);

pub struct ClientRt {
    pub tx: UnboundedSender<Vec<u8>>,
    pub hello: bool,
    pub attached: Option<Id>,
}

pub struct Inner {
    pub state: AppState,
    pub config: Config,
    pub panes: HashMap<Id, PaneRt>,
    pub clients: HashMap<u64, ClientRt>,
    /// (cols, rows) applied to every PTY.
    pub size: (u16, u16),
    pub next_gen: u64,
    /// Build factory runtime (effect queue, held effects, pending prompts).
    pub factory: FactoryRt,
    /// Wakes the usage poller (`ClientMsg::RefreshUsage`).
    pub usage_kick: Arc<Notify>,
    next_client: u64,
    save_tx: UnboundedSender<()>,
}

pub type Shared = Arc<Mutex<Inner>>;

/// Lock, recovering from poisoning (a panic elsewhere must not take the daemon down).
pub fn lock(s: &Shared) -> MutexGuard<'_, Inner> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

impl Inner {
    /// State changed: broadcast to Hello'd clients and schedule a (debounced) save.
    pub fn changed(&mut self) {
        super::factory::sync_waiting(&mut self.state, now_secs());
        self.broadcast_state();
        self.persist();
    }
    pub fn persist(&self) {
        let _ = self.save_tx.send(());
    }
    pub fn broadcast_state(&self) {
        let line = encode(&ServerMsg::State(self.state.clone()));
        for c in self.clients.values().filter(|c| c.hello) {
            let _ = c.tx.send(line.clone());
        }
    }
    pub fn send(&self, cid: u64, msg: &ServerMsg) {
        if let Some(c) = self.clients.get(&cid) {
            let _ = c.tx.send(encode(msg));
        }
    }
    pub(crate) fn error(&self, cid: u64, e: impl std::fmt::Display) {
        dlog!("error for client {cid}: {e}");
        self.send(cid, &ServerMsg::Error(e.to_string()));
    }
    /// Nobody watches this pane any more (it is gone).
    pub(crate) fn detach(&mut self, pane_id: &str) {
        for c in self.clients.values_mut() {
            if c.attached.as_deref() == Some(pane_id) {
                c.attached = None;
            }
        }
    }
    pub(crate) fn kill_pane(&mut self, pane_id: &str) {
        if let Some(mut rt) = self.panes.remove(pane_id) {
            rt.kill();
        }
    }
    /// Daemon state without a daemon: nothing is saved, no panes run. Keep the receiver.
    #[cfg(test)]
    pub(crate) fn for_test(state: AppState) -> (Inner, tokio::sync::mpsc::UnboundedReceiver<()>) {
        let (save_tx, save_rx) = unbounded_channel();
        let config = Config {
            notifications: false,
            ..Default::default()
        };
        let g = Inner {
            state,
            config,
            panes: HashMap::new(),
            clients: HashMap::new(),
            size: (80, 24),
            next_gen: 0,
            factory: FactoryRt::new().0,
            usage_kick: Arc::new(Notify::new()),
            next_client: 0,
            save_tx,
        };
        (g, save_rx)
    }
    fn kill_all(&mut self) {
        for (_, mut rt) in self.panes.drain() {
            rt.kill();
        }
    }
}

pub async fn serve() -> anyhow::Result<()> {
    let sock = Paths::socket();
    if sock.exists() {
        if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            anyhow::bail!("a mimir daemon is already running on {}", sock.display());
        }
        // Stale socket of a previous daemon: remove so we can bind.
        std::fs::remove_file(&sock)?;
    }
    if let Some(dir) = sock.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let listener = UnixListener::bind(&sock)?;
    dlog!(
        "daemon {} listening on {}",
        std::process::id(),
        sock.display()
    );

    let config = Config::load();
    let state_path = super::state_file();
    let mut state = store::load(&state_path);
    store::merge_config_projects(&mut state, &config);
    let retired = factory::prune_retired_panes(&mut state);
    if !retired.is_empty() {
        dlog!("pruned retired worker panes: {retired:?}");
    }
    // Run agents that were mid-turn when the daemon stopped; resumed, they would sit idle.
    let interrupted: Vec<Id> = factory::interrupted_panes(&state);
    let hub_interrupted = hub::interrupted(&state);
    for s in state.sessions.iter_mut() {
        for p in s.panes.iter_mut() {
            p.status = Status::Exited;
        }
    }

    if state.worker_slots == 0 {
        state.worker_slots = config.factory.worker_slots.max(1);
    }

    let (save_tx, mut save_rx) = unbounded_channel::<()>();
    let (factory_rt, factory_rx) = FactoryRt::new();
    let shared: Shared = Arc::new(Mutex::new(Inner {
        state,
        config,
        panes: HashMap::new(),
        clients: HashMap::new(),
        size: (120, 40),
        next_gen: 0,
        factory: factory_rt,
        usage_kick: Arc::new(Notify::new()),
        next_client: 0,
        save_tx,
    }));
    tokio::spawn(factory::executor(shared.clone(), factory_rx));

    // Respawn panes of live sessions (except factory panes that are meant to be down).
    {
        let mut g = lock(&shared);
        let ids: Vec<Id> = g
            .state
            .sessions
            .iter()
            .filter(|s| !s.archived)
            .flat_map(|s| s.panes.iter().map(|p| p.id.clone()))
            .filter(|id| !factory::pane_dormant(&g.state, id))
            .collect();
        for id in interrupted {
            if ids.contains(&id) {
                dlog!("pane {id} was interrupted mid-turn; resuming it with a nudge");
                g.factory
                    .pending_prompts
                    .insert(id, mimir_core::factory::prompts::interrupted());
            }
        }
        for (id, prompt) in hub_interrupted {
            if ids.contains(&id) {
                dlog!("hub pane {id} was interrupted mid-turn; resuming it with a nudge");
                g.factory.pending_prompts.insert(id, prompt);
            }
        }
        for id in ids {
            let _ = pty::spawn(&shared, &mut g, &id);
        }
        g.persist();
    }
    // Runs syna was reviewing keep waiting for their iteration.
    factory::reattach_syna(&shared);
    factory::recheck_diffs(&shared);

    // Debounced saver.
    {
        let shared = shared.clone();
        let path = state_path.clone();
        tokio::spawn(async move {
            while save_rx.recv().await.is_some() {
                tokio::time::sleep(SAVE_DEBOUNCE).await;
                while save_rx.try_recv().is_ok() {}
                let st = lock(&shared).state.clone();
                let path = path.clone();
                let r = tokio::task::spawn_blocking(move || store::save(&path, &st)).await;
                if let Ok(Err(e)) = r {
                    dlog!("saving state failed: {e:#}");
                }
            }
        });
    }

    // Output-activity idle ticker.
    {
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(500));
            loop {
                iv.tick().await;
                let mut g = lock(&shared);
                let quiet: Vec<Id> = g
                    .panes
                    .iter()
                    .filter(|(_, rt)| {
                        !rt.hooked && rt.alive && rt.last_output.elapsed() >= IDLE_AFTER
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                let mut changed = false;
                for id in quiet {
                    if let Some((s, i)) = g.state.find_pane_mut(&id)
                        && s.panes[i].status == Status::Working
                    {
                        s.panes[i].status = Status::Idle;
                        changed = true;
                    }
                }
                if changed {
                    g.changed();
                }
                factory::schedule(&mut g);
                factory::flush_stalled_inboxes(&mut g);
                hub::flush(&mut g);
                factory::live_diffs(&mut g, &shared);
            }
        });
    }

    // Built-in subagents of hubs.
    tokio::spawn(subagents::watch(shared.clone()));

    // Plan usage poller.
    {
        let shared = shared.clone();
        let kick = lock(&shared).usage_kick.clone();
        tokio::spawn(usage_poller(shared, kick));
    }

    // Signals → clean shutdown.
    {
        let shared = shared.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut term), Ok(mut int)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::interrupt()),
            ) else {
                return;
            };
            tokio::select! {
                _ = term.recv() => {},
                _ = int.recv() => {},
            }
            shutdown(&shared);
        });
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let shared = shared.clone();
        tokio::spawn(async move {
            handle_conn(shared, stream).await;
        });
    }
}

/// Fetch every agent's plan usage at startup, every `USAGE_EVERY`, and when kicked
/// (rate-limited to one attempt per `USAGE_MIN_GAP`).
async fn usage_poller(shared: Shared, kick: Arc<Notify>) {
    let mut last: Option<tokio::time::Instant> = None;
    // Token stats of all Claude sessions, rescanned (incrementally) with each fetch.
    let scanner = Arc::new(std::sync::Mutex::new(crate::token_stats::Scanner::default()));
    loop {
        if let Some(at) = last {
            tokio::select! {
                _ = tokio::time::sleep_until(at + USAGE_EVERY) => {}
                _ = kick.notified() => {
                    if at.elapsed() < USAGE_MIN_GAP {
                        continue;
                    }
                }
            }
        }
        last = Some(tokio::time::Instant::now());
        let results = tokio::task::spawn_blocking(|| {
            usage::providers()
                .into_iter()
                .map(|p| (p.agent(), p.fetch()))
                .collect::<Vec<_>>()
        })
        .await;
        let Ok(results) = results else { continue };
        let sc = scanner.clone();
        let stats = tokio::task::spawn_blocking(move || {
            let root = crate::agents::claude::claude_dirs()?.0.join("projects");
            let mut sc = sc.lock().unwrap_or_else(|e| e.into_inner());
            Some(sc.scan(&root, now_secs()))
        })
        .await
        .ok()
        .flatten();
        let now = now_secs();
        let mut g = lock(&shared);
        if stats.is_some() {
            g.state.token_stats = stats;
        }
        for (agent, r) in results {
            let idx = g.state.usage.iter().position(|u| u.agent == agent);
            match r {
                Ok(mut u) => {
                    u.fetched_at = now;
                    u.error = None;
                    let prev = idx.map(|i| &g.state.usage[i].history);
                    u.history = usage::merge_history(prev, &u.windows, now);
                    match idx {
                        Some(i) => g.state.usage[i] = u,
                        None => g.state.usage.push(u),
                    }
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    dlog!("usage {agent}: {msg}");
                    match idx {
                        Some(i) => g.state.usage[i].error = Some(msg),
                        None => g.state.usage.push(mimir_core::usage::AgentUsage {
                            agent: agent.into(),
                            plan: None,
                            windows: vec![],
                            fetched_at: 0,
                            error: Some(msg),
                            history: Default::default(),
                        }),
                    }
                }
            }
        }
        g.changed();
    }
}

fn shutdown(shared: &Shared) -> ! {
    let mut g = lock(shared);
    dlog!("shutting down");
    g.kill_all();
    for s in g.state.sessions.iter_mut() {
        for p in s.panes.iter_mut() {
            // Will be respawned on next start; keep "Exited" out of the saved file noise.
            // Working/Waiting stay, so the next start knows which run agents to nudge.
            if !s.archived && !matches!(p.status, Status::Working | Status::Waiting) {
                p.status = Status::Idle;
            }
        }
    }
    if let Err(e) = store::save(&super::state_file(), &g.state) {
        dlog!("saving state failed: {e:#}");
    }
    std::process::exit(0)
}

async fn handle_conn(shared: Shared, stream: UnixStream) {
    let (rd, mut wr) = stream.into_split();
    let (tx, mut rx) = unbounded_channel::<Vec<u8>>();
    let cid = {
        let mut g = lock(&shared);
        g.next_client += 1;
        let cid = g.next_client;
        g.clients.insert(
            cid,
            ClientRt {
                tx,
                hello: false,
                attached: None,
            },
        );
        cid
    };
    let writer = tokio::spawn(async move {
        while let Some(buf) = rx.recv().await {
            if wr.write_all(&buf).await.is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(rd).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        match decode::<ClientMsg>(&line) {
            Ok(msg) => handle(&shared, cid, msg).await,
            Err(e) => lock(&shared).error(cid, format!("bad message: {e}")),
        }
    }
    lock(&shared).clients.remove(&cid);
    // Dropping the sender (removed above) ends the writer once its queue is flushed.
    let _ = writer.await;
}

async fn handle(shared: &Shared, cid: u64, msg: ClientMsg) {
    match msg {
        ClientMsg::Hello { .. } => {
            let mut g = lock(shared);
            if let Some(c) = g.clients.get_mut(&cid) {
                c.hello = true;
            }
            let st = ServerMsg::State(g.state.clone());
            g.send(cid, &st);
        }
        ClientMsg::Attach { pane_id } => {
            let mut g = lock(shared);
            let data = g
                .panes
                .get(&pane_id)
                .map(|rt| crate::pty::snapshot(rt.parser.screen()))
                .unwrap_or_default();
            if let Some(c) = g.clients.get_mut(&cid) {
                c.attached = Some(pane_id.clone());
            }
            g.send(cid, &ServerMsg::Snapshot { pane_id, data });
        }
        ClientMsg::Detach => {
            if let Some(c) = lock(shared).clients.get_mut(&cid) {
                c.attached = None;
            }
        }
        ClientMsg::Input { pane_id, data } => {
            let mut g = lock(shared);
            // Keys pressed at a permission prompt or dialog answer it; they are no draft.
            let at_prompt = g
                .state
                .find_pane(&pane_id)
                .is_some_and(|p| p.status == Status::Waiting);
            if let Some(rt) = g.panes.get_mut(&pane_id) {
                if !at_prompt {
                    rt.draft = hub::draft_after(rt.draft, &data);
                }
                if let Some(tx) = &rt.input {
                    let _ = tx.send(data);
                }
            }
        }
        ClientMsg::Resize { cols, rows } => {
            if cols == 0 || rows == 0 {
                return;
            }
            let mut g = lock(shared);
            if g.size == (cols, rows) {
                return;
            }
            g.size = (cols, rows);
            for rt in g.panes.values_mut() {
                rt.resize(cols, rows);
            }
        }
        ClientMsg::AddProject {
            path,
            name,
            default_agent,
        } => {
            add_project(shared, cid, path, name, default_agent);
        }
        ClientMsg::CreateSession {
            project_id,
            title,
            worktree,
            branch,
            agent,
            hub,
        } => {
            create_session(shared, cid, project_id, title, worktree, branch, agent, hub).await;
        }
        ClientMsg::MakeHub {
            session_id,
            pane_id,
        } => hub::make_hub(shared, cid, &session_id, &pane_id).await,
        ClientMsg::Hub { pane_id, cmd } => hub::command(shared, cid, &pane_id, cmd).await,
        ClientMsg::CloseChild {
            session_id,
            child_id,
        } => {
            let mut g = lock(shared);
            match hub::close_child(&mut g, &session_id, &child_id, "you") {
                Ok(msg) => g.send(cid, &ServerMsg::Notice(msg)),
                Err(e) => g.error(cid, e),
            }
        }
        ClientMsg::ReadSubagent {
            session_id,
            agent_id,
            offset,
        } => {
            let msg = match subagents::read(shared, &session_id, &agent_id, offset).await {
                Ok((next, lines)) => ServerMsg::SubagentText {
                    session_id,
                    agent_id,
                    from: offset,
                    offset: next,
                    lines,
                },
                Err(e) => ServerMsg::Error(e),
            };
            lock(shared).send(cid, &msg);
        }
        ClientMsg::AdoptSession {
            project_id,
            cwd,
            agent,
            agent_session_id,
            pid,
            title,
        } => {
            super::adopt::adopt_session(
                shared,
                cid,
                project_id,
                cwd,
                agent,
                agent_session_id,
                pid,
                title,
            )
            .await;
        }
        ClientMsg::AddPane { session_id, pane } => {
            let mut g = lock(shared);
            let Some(s) = g.state.session(&session_id) else {
                return g.error(cid, "no such session");
            };
            if s.archived {
                return g.error(cid, "session is archived");
            }
            let Some(project) = g.state.project(&s.project_id) else {
                return g.error(cid, "session's project is missing");
            };
            let cwd = s.cwd(project);
            let branch = match &s.worktree {
                Some(w) => Some(w.branch.clone()),
                None => current_branch(&cwd),
            };
            let project_id = s.project_id.clone();
            let pane = match pane {
                NewPane::Agent(a) => new_agent_pane(&a, cwd),
                NewPane::Shell => new_shell_pane(cwd),
                NewPane::Review(tool) => {
                    let base = factory::base_for_project(&mut g, &project_id);
                    let on_base = branch.as_deref() == Some(base.as_str());
                    match tool {
                        ReviewTool::Builtin => {
                            let mut p = new_agent_pane("claude", cwd);
                            p.title = "review".into();
                            g.factory
                                .pending_prompts
                                .insert(p.id.clone(), prompts::session_review(&base, on_base));
                            p
                        }
                        ReviewTool::Syna => {
                            let mut p = new_shell_pane(cwd);
                            p.title = "syna".into();
                            p.command = Some(g.config.syna_command().to_string());
                            p
                        }
                    }
                }
            };
            let pane_id = pane.id.clone();
            g.state.session_mut(&session_id).unwrap().panes.push(pane);
            if let Err(e) = pty::spawn(shared, &mut g, &pane_id) {
                g.error(cid, format!("could not start pane: {e:#}"));
            }
            g.changed();
        }
        ClientMsg::ClosePane { pane_id } => {
            let mut g = lock(shared);
            match hub::close_pane(&mut g, &pane_id) {
                Some(Ok(msg)) => return g.send(cid, &ServerMsg::Notice(msg)),
                Some(Err(e)) => return g.error(cid, e),
                None => {}
            }
            g.kill_pane(&pane_id);
            if let Some((s, i)) = g.state.find_pane_mut(&pane_id) {
                s.panes.remove(i);
            }
            g.detach(&pane_id);
            g.changed();
        }
        ClientMsg::Archive {
            session_id,
            remove_worktree,
        } => {
            archive(shared, cid, session_id, remove_worktree).await;
        }
        ClientMsg::Unarchive { session_id } => {
            let mut g = lock(shared);
            let Some(s) = g.state.session_mut(&session_id) else {
                return g.error(cid, "no such session");
            };
            s.archived = false;
            let ids: Vec<Id> = s.panes.iter().map(|p| p.id.clone()).collect();
            for id in ids {
                if let Err(e) = pty::spawn(shared, &mut g, &id) {
                    g.error(cid, format!("could not restart pane: {e:#}"));
                }
            }
            g.changed();
        }
        ClientMsg::RestartPane { pane_id } => {
            let mut g = lock(shared);
            if g.state
                .sessions
                .iter()
                .any(|s| s.archived && s.panes.iter().any(|p| p.id == pane_id))
            {
                return g.error(cid, "session is archived");
            }
            // A hub child with a result still expected carries on with its task.
            if let Some(prompt) = hub::restart_child_prompt(&g.state, &pane_id) {
                g.factory.pending_prompts.insert(pane_id.clone(), prompt);
            }
            if let Err(e) = pty::spawn(shared, &mut g, &pane_id) {
                g.factory.pending_prompts.remove(&pane_id);
                g.error(cid, format!("could not restart pane: {e:#}"));
            }
            g.changed();
        }
        ClientMsg::UpdateUi(ui) => {
            let mut g = lock(shared);
            if g.state.ui != ui {
                g.state.ui = ui;
                g.persist();
            }
        }
        ClientMsg::Compact { pane_ids } => {
            let g = lock(shared);
            for pane_id in pane_ids {
                let Some(tx) = g.panes.get(&pane_id).and_then(|rt| rt.input.clone()) else {
                    continue;
                };
                let _ = tx.send(b"/compact".to_vec());
                // Submit separately: typed in one burst, the Enter can land before Claude's
                // input box has taken the text.
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    let _ = tx.send(b"\r".to_vec());
                });
            }
        }
        ClientMsg::Hook {
            agent,
            pane_id,
            payload,
        } => {
            on_hook(shared, &agent, &pane_id, &payload);
        }
        ClientMsg::Shutdown => shutdown(shared),

        // ---- Build factory ----
        ClientMsg::NewRun {
            project_id,
            request,
            target,
            skip_review,
            in_place,
            reviewer,
            approve_findings,
        } => {
            let mut g = lock(shared);
            let Some(project) = g.state.project(&project_id) else {
                return g.error(cid, "no such project");
            };
            // Refuse up front instead of creating a run that fails on `git worktree add`.
            if !project.path.is_dir() {
                let msg = format!(
                    "project {} is gone: {} does not exist",
                    project.name,
                    project.path.display()
                );
                return g.error(cid, msg);
            }
            if !project.path.join(".git").exists() {
                let msg = format!(
                    "project {} is not a git repository ({})",
                    project.name,
                    project.path.display()
                );
                return g.error(cid, msg);
            }
            if request.trim().is_empty() {
                return g.error(cid, "empty request");
            }
            let mut run = Run::new(new_id(), project_id.clone(), request.trim().to_string());
            run.skip_review = skip_review;
            run.reviewer = reviewer;
            run.approve_findings = approve_findings;
            if in_place {
                // Work on whatever branch the project folder has checked out.
                let branch = match checked_out_branch(&project.path) {
                    Ok(b) => b,
                    Err(msg) => return g.error(cid, msg),
                };
                run.in_place = true;
                run.target = Target::LocalMerge;
                run.base = branch;
            } else {
                run.target = target;
                run.base = factory::base_for_project(&mut g, &project_id);
            }
            run.log("you", "new request", now_secs());
            let run_id = run.id.clone();
            dlog!("new run {} ({})", run.short_id(), run.title);
            g.state.runs.push(run);
            g.changed();
            factory::schedule(&mut g);
            g.send(cid, &ServerMsg::FocusRun { run_id });
        }
        ClientMsg::AnswerIntake {
            run_id,
            answers,
            mode,
        } => {
            run_event(shared, cid, &run_id, Event::AnswerIntake { answers, mode });
        }
        ClientMsg::OverrideFinding { run_id, finding_id } => {
            run_event(shared, cid, &run_id, Event::OverrideFinding { finding_id });
        }
        ClientMsg::ApproveFindings { run_id, skip } => {
            run_event(shared, cid, &run_id, Event::ApproveFindings { skip });
        }
        ClientMsg::MessageAgent {
            run_id,
            pane_id,
            text,
        } => {
            run_event(shared, cid, &run_id, Event::MessageAgent { pane_id, text });
        }
        ClientMsg::SendToRun { run_id, from, text } => {
            let mut g = lock(shared);
            match factory::send_to_run(&mut g, &run_id, &from, &text) {
                Ok(msg) => g.send(cid, &ServerMsg::Notice(msg)),
                Err(e) => g.error(cid, e),
            }
        }
        ClientMsg::AnswerAgent {
            run_id,
            pane_id,
            text,
        } => {
            run_event(shared, cid, &run_id, Event::AnswerAgent { pane_id, text });
        }
        ClientMsg::FullReview { run_id } => run_event(shared, cid, &run_id, Event::FullReview),
        ClientMsg::SetRunOptions {
            run_id,
            skip_review,
            approve_findings,
            target,
        } => run_event(
            shared,
            cid,
            &run_id,
            Event::SetOptions {
                skip_review,
                approve_findings,
                target,
            },
        ),
        ClientMsg::PauseRun { run_id } => run_event(shared, cid, &run_id, Event::Pause),
        ClientMsg::ResumeRun { run_id } => {
            let mut g = lock(shared);
            if factory::dispatch_locked(&mut g, &run_id, Event::Resume) {
                factory::flush_inbox(&mut g, &run_id);
            } else {
                g.error(cid, "no such run");
            }
        }
        ClientMsg::AbortRun { run_id } => run_event(shared, cid, &run_id, Event::Abort),
        ClientMsg::Gate { run_id, action } => run_event(shared, cid, &run_id, Event::Gate(action)),
        ClientMsg::Escalation { run_id, action } => {
            run_event(shared, cid, &run_id, Event::Escalation(action));
        }
        ClientMsg::FollowUp { run_id, accept } => {
            run_event(shared, cid, &run_id, Event::FollowUp { accept });
        }
        ClientMsg::ArchiveRun { run_id } => {
            run_event(shared, cid, &run_id, Event::Archive);
        }
        ClientMsg::SetWorkerSlots(n) => {
            let mut g = lock(shared);
            let n = if n == 0 {
                g.config.factory.worker_slots.max(1)
            } else {
                n.min(32)
            };
            if g.state.worker_slots != n {
                g.state.worker_slots = n;
                g.changed();
                factory::schedule(&mut g);
            }
        }
        ClientMsg::ReloadConfig => {
            let mut g = lock(shared);
            match mimir_core::config_edit::try_load(&Paths::config_file()) {
                Err(e) => g.error(cid, format!("config not reloaded: {e}")),
                Ok(new) => {
                    let slots_changed = new.factory.worker_slots != g.config.factory.worker_slots;
                    g.config = new;
                    let cfg = g.config.clone();
                    store::merge_config_projects(&mut g.state, &cfg);
                    if slots_changed {
                        g.state.worker_slots = g.config.factory.worker_slots.max(1);
                    }
                    g.changed();
                    factory::schedule(&mut g);
                }
            }
        }
        ClientMsg::Report { pane_id, report } => {
            let mut g = lock(shared);
            let Some((run_id, verdict)) = g.state.run_for_pane(&pane_id).map(|(r, _)| {
                (
                    r.id.clone(),
                    mimir_core::factory::engine::check_report(r, &pane_id, &report),
                )
            }) else {
                return g.error(cid, format!("pane {pane_id} is not part of a factory run"));
            };
            match verdict {
                Err(msg) => {
                    let text = format!("rejected a report: {msg}");
                    factory::dispatch_locked(
                        &mut g,
                        &run_id,
                        Event::Log {
                            who: "mimir".into(),
                            text,
                        },
                    );
                    g.error(cid, msg);
                }
                Ok(msg) => {
                    factory::dispatch_locked(&mut g, &run_id, Event::Report { pane_id, report });
                    g.send(cid, &ServerMsg::Notice(msg));
                }
            }
        }
        ClientMsg::RefreshUsage => {
            lock(shared).usage_kick.notify_one();
        }
        ClientMsg::Query => {
            let g = lock(shared);
            g.send(cid, &ServerMsg::State(g.state.clone()));
        }
    }
}

/// Apply a user event to a run, replying with an error if the run doesn't exist.
fn run_event(shared: &Shared, cid: u64, run_id: &str, ev: Event) {
    let mut g = lock(shared);
    if !factory::dispatch_locked(&mut g, run_id, ev) {
        g.error(cid, "no such run");
    }
}

/// The checked-out branch in `cwd`, if it is a git checkout.
fn current_branch(cwd: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub(crate) fn new_agent_pane(agent: &str, cwd: PathBuf) -> Pane {
    Pane {
        id: new_id(),
        kind: PaneKind::Agent {
            agent: agent.to_string(),
            agent_session_id: None,
        },
        cwd,
        title: agent.to_string(),
        status: Status::Idle,
        last_output: 0,
        context_tokens: None,
        tokens: Default::default(),
        command: None,
    }
}

fn new_shell_pane(cwd: PathBuf) -> Pane {
    Pane {
        id: new_id(),
        kind: PaneKind::Shell,
        cwd,
        title: "shell".into(),
        status: Status::Idle,
        last_output: 0,
        context_tokens: None,
        tokens: Default::default(),
        command: None,
    }
}

fn add_project(
    shared: &Shared,
    cid: u64,
    path: PathBuf,
    name: Option<String>,
    default_agent: Option<String>,
) {
    let mut g = lock(shared);
    let path = match std::fs::canonicalize(&path) {
        Ok(p) if p.is_dir() => p,
        Ok(p) => return g.error(cid, format!("{} is not a directory", p.display())),
        Err(e) => return g.error(cid, format!("{}: {e}", path.display())),
    };
    if g.state
        .projects
        .iter()
        .any(|p| store::canonical(&p.path) == path)
    {
        return g.send(
            cid,
            &ServerMsg::Notice(format!("project {} already added", path.display())),
        );
    }
    let project = Project {
        id: new_id(),
        name: name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| store::dir_name(&path)),
        path,
        default_agent: default_agent
            .filter(|a| !a.trim().is_empty())
            .unwrap_or_else(|| g.config.default_agent.clone()),
    };
    dlog!(
        "added project {} at {}",
        project.name,
        project.path.display()
    );
    g.state.projects.push(project);
    g.changed();
}

/// Create a git worktree for a new session (or factory run) of `project`. `name` is the
/// slug for the directory and the default `mimir/<name>` branch.
pub(crate) async fn make_worktree(
    shared: &Shared,
    project: &Project,
    name: &str,
    branch: Option<&str>,
) -> anyhow::Result<Worktree> {
    let taken_paths: Vec<PathBuf> = lock(shared)
        .state
        .sessions
        .iter()
        .filter_map(|s| s.worktree.as_ref().map(|w| w.path.clone()))
        .collect();
    let branches = worktree::local_branches(&project.path).await;
    let (path, branch) = worktree::plan(
        &super::worktrees_dir(),
        &project.name,
        name,
        branch,
        |p| p.exists() || taken_paths.iter().any(|t| t == p),
        |b| branches.iter().any(|x| x == b),
    );
    let (branch, created_branch) = worktree::add(&project.path, &path, &branch).await?;
    dlog!(
        "created worktree {} on {} ({} branch)",
        path.display(),
        branch,
        if created_branch { "new" } else { "existing" }
    );
    Ok(Worktree {
        path,
        branch,
        created_branch,
    })
}

#[allow(clippy::too_many_arguments)]
async fn create_session(
    shared: &Shared,
    cid: u64,
    project_id: Id,
    title: String,
    use_worktree: bool,
    branch: Option<String>,
    agent: String,
    hub: bool,
) {
    let project = {
        let g = lock(shared);
        let Some(p) = g.state.project(&project_id).cloned() else {
            return g.error(cid, "no such project");
        };
        p
    };
    let agent = if agent.trim().is_empty() {
        project.default_agent.clone()
    } else {
        agent
    };
    if hub && let Err(e) = hub::check_agent(&agent) {
        return lock(shared).error(cid, e);
    }
    let title = if title.trim().is_empty() {
        "task".to_string()
    } else {
        title.trim().to_string()
    };

    let wt = if use_worktree {
        match make_worktree(shared, &project, &keyword_slug(&title), branch.as_deref()).await {
            Ok(wt) => Some(wt),
            Err(e) => return lock(shared).error(cid, format!("{e:#}")),
        }
    } else {
        None
    };

    let mut g = lock(shared);
    let cwd = wt
        .as_ref()
        .map(|w| w.path.clone())
        .unwrap_or_else(|| project.path.clone());
    let pane = new_agent_pane(&agent, cwd);
    let pane_id = pane.id.clone();
    let session = Session {
        id: new_id(),
        project_id: project.id.clone(),
        title,
        worktree: wt,
        panes: vec![pane],
        created_at: now_secs(),
        archived: false,
        run_id: None,
        hub: hub.then(|| mimir_core::hub::Hub::new(pane_id.clone())),
    };
    let session_id = session.id.clone();
    g.state.sessions.push(session);
    if let Err(e) = pty::spawn(shared, &mut g, &pane_id) {
        g.error(cid, format!("could not start agent: {e:#}"));
    }
    g.changed();
    g.send(cid, &ServerMsg::Focus { session_id });
}

pub(crate) async fn archive(shared: &Shared, cid: u64, session_id: Id, remove_worktree: bool) {
    let target = {
        let mut g = lock(shared);
        let Some(s) = g.state.session(&session_id) else {
            return g.error(cid, "no such session");
        };
        let ids: Vec<Id> = s.panes.iter().map(|p| p.id.clone()).collect();
        let target = if remove_worktree {
            s.worktree
                .clone()
                .and_then(|w| g.state.project(&s.project_id).map(|p| (p.path.clone(), w)))
        } else {
            None
        };
        for id in &ids {
            g.kill_pane(id);
        }
        let s = g.state.session_mut(&session_id).unwrap();
        s.archived = true;
        for p in s.panes.iter_mut() {
            p.status = Status::Exited;
        }
        if let Some(h) = &mut s.hub {
            hub::archived(h, now_secs());
        }
        g.changed();
        target
    };
    if let Some((repo, wt)) = target {
        match worktree::remove(&repo, &wt.path, &wt.branch, wt.created_branch).await {
            Ok(()) => {
                let what = if wt.created_branch {
                    format!("removed worktree and branch {}", wt.branch)
                } else {
                    format!("removed worktree (kept branch {})", wt.branch)
                };
                dlog!("{what} at {}", wt.path.display());
                lock(shared).send(cid, &ServerMsg::Notice(what));
            }
            Err(e) => lock(shared).error(cid, format!("{e:#}")),
        }
    }
}

pub(crate) fn on_hook(shared: &Shared, agent: &str, pane_id: &str, payload: &serde_json::Value) {
    let Some(adapter) = agents::adapter(agent) else {
        return;
    };
    let mut events: Vec<AgentEvent> =
        guard("adapter.map_hook", || adapter.map_hook(payload)).unwrap_or_default();
    // Reads the agent's transcript; done before taking the lock.
    let context = guard("adapter.context_tokens", || adapter.context_tokens(payload)).flatten();
    let totals = guard("adapter.token_totals", || adapter.token_totals(payload)).flatten();
    let mut idle = events.contains(&AgentEvent::Idle);
    let last_message = if idle {
        guard("adapter.last_message", || adapter.last_message(payload)).flatten()
    } else {
        None
    };
    let needs_input = events.contains(&AgentEvent::NeedsInput);
    let question = if needs_input {
        guard("adapter.question", || adapter.question(payload)).flatten()
    } else {
        None
    };
    // Working again: the last Working comes after the last NeedsInput.
    let resumed = events.iter().rposition(|e| *e == AgentEvent::Working)
        > events.iter().rposition(|e| *e == AgentEvent::NeedsInput);
    if events.is_empty() && context.is_none() && totals.is_none() {
        return;
    }

    let mut g = lock(shared);
    let g = &mut *g;
    // In a hub, hooks of a built-in subagent say nothing about the agent itself: one running
    // in the background must not mark an idle orchestrator as working.
    let in_hub = g.state.hub_for_pane(pane_id).is_some();
    let from_subagent = in_hub
        && payload
            .get("agent_id")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
    let subagent_works = from_subagent && !needs_input && events.contains(&AgentEvent::Working);
    if from_subagent {
        events.retain(|e| !matches!(e, AgentEvent::Working | AgentEvent::Idle));
        idle = false;
    }
    // The agent is up once it reports. A pane started with a prompt isn't ready at its
    // SessionStart (the prompt's turn follows); one resumed without a prompt is, and then
    // nothing else would flush messages that waited for it.
    let only_session_start = events
        .iter()
        .all(|e| matches!(e, AgentEvent::SessionStarted { .. }));
    let mut came_up = false;
    if let Some(rt) = g.panes.get_mut(pane_id)
        && !(only_session_start && rt.boot_prompt)
        && !from_subagent
    {
        came_up = !rt.ready && only_session_start;
        rt.ready = true;
    }
    if came_up
        && let Some(run_id) = g
            .state
            .runs
            .iter()
            .find(|r| r.orchestrator_pane.as_deref() == Some(pane_id))
            .map(|r| r.id.clone())
    {
        factory::flush_inbox(g, &run_id);
    }
    let Some((session, idx)) = g.state.find_pane_mut(pane_id) else {
        dlog!("hook for unknown pane {pane_id}");
        return;
    };
    let mut changed = false;
    let mut notify: Option<String> = None;
    let mut run_tokens = None;
    let pane_cwd = session.panes[idx].cwd.clone();
    if let Some(tokens) = context
        && session.panes[idx].context_tokens != tokens
    {
        session.panes[idx].context_tokens = tokens;
        changed = true;
    }
    if let Some((key, t)) = totals
        && session.panes[idx].tokens.get(&key) != Some(&t)
    {
        session.panes[idx].tokens.insert(key, t);
        changed = true;
        run_tokens = session
            .run_id
            .clone()
            .map(|rid| (rid, session.panes[idx].token_totals()));
    }
    if in_hub {
        if changed {
            session.sample_hub_tokens(now_secs());
        }
        // A subagent's permission prompt is the pane's; once it carries on, the pane is back
        // to what it was before.
        let status = session.panes[idx].status;
        if let Some(rt) = g.panes.get_mut(pane_id) {
            if needs_input && status != Status::Waiting {
                rt.before_wait = if events.contains(&AgentEvent::Working) {
                    Status::Working
                } else {
                    status
                };
            } else if subagent_works && status == Status::Waiting {
                session.panes[idx].status = rt.before_wait;
                changed = true;
            }
        }
    }
    for ev in &events {
        if let AgentEvent::SessionStarted { id } = ev
            && let PaneKind::Agent {
                agent_session_id, ..
            } = &mut session.panes[idx].kind
            && agent_session_id.as_deref() != Some(id.as_str())
        {
            *agent_session_id = Some(id.clone());
            changed = true;
        }
        if let Some(out) = guard("state_machine::apply", || {
            state_machine::apply(session, idx, ev)
        }) {
            changed |= out.changed;
            if out.notify.is_some() {
                notify = out.notify;
            }
        }
    }
    let session_id = session.id.clone();
    let title = session.title.clone();
    if let Some((rid, t)) = run_tokens
        && let Some(run) = g.state.run_mut(&rid)
        && run.record_tokens(pane_id, t, mimir_core::model::now_secs())
    {
        changed = true;
    }
    if changed {
        g.changed();
    }
    if in_hub {
        let doing = factory::is_tool_start(payload)
            .then(|| factory::describe_tool(payload, &pane_cwd))
            .flatten();
        return hub::after_hook(
            g,
            pane_id,
            hub::HookInfo {
                from_subagent,
                idle,
                needs_input,
                last_message,
                notify,
                doing,
            },
        );
    }
    // The generic "finished"/"needs input" notification, unless the run raised its own.
    let generic = |g: &Inner| {
        if let Some(body) = notify
            && g.config.notifications
        {
            // Skip if someone is looking at this session right now.
            let watched = g.clients.values().any(|c| {
                c.attached.as_ref().is_some_and(|a| {
                    g.state
                        .session(&session_id)
                        .is_some_and(|s| s.panes.iter().any(|p| &p.id == a))
                })
            });
            if !watched {
                notify::desktop(format!("mimir: {title}"), body);
            }
        }
    };

    // Factory run panes: track worker edits and turns that end without a report. A landed
    // (Done) run's orchestrator still goes through the run (its Stop flushes the inbox).
    let Some((run_id, closed)) = g
        .state
        .run_for_pane(pane_id)
        .map(|(r, _)| (r.id.clone(), r.is_closed()))
    else {
        return generic(g);
    };
    if closed {
        return generic(g);
    }
    let snapshot = |g: &Inner| {
        g.state
            .run(&run_id)
            .map(|r| (r.needs_you(), r.agent_question(pane_id).cloned()))
            .unwrap_or((false, None))
    };
    let before = snapshot(g);
    if let Some(file) = factory::edited_file(payload)
        && factory::record_edit(&mut g.state, pane_id, &pane_cwd, &file)
    {
        g.changed();
    }
    // The reviewer starting a turn (Claude only; see `ReviewerActivity::armed`).
    let prompt_start =
        payload.get("hook_event_name").and_then(|v| v.as_str()) == Some("UserPromptSubmit");
    if prompt_start && factory::arm_reviewer(&mut g.state, pane_id) {
        g.changed();
    }
    // Live "doing now" line.
    if factory::is_tool_start(payload)
        && let Some(doing) = factory::describe_tool(payload, &pane_cwd)
        && factory::set_doing(&mut g.state, pane_id, doing, now_secs())
    {
        g.changed();
    }
    let existing = g
        .state
        .runs
        .iter()
        .find(|r| r.id == run_id)
        .and_then(|r| r.agent_question(pane_id))
        .map(|q| q.kind);
    if needs_input {
        let asked = match question {
            Some(q) => Some(q),
            // Unknown prompt: don't overwrite a question we know more about.
            None if existing.is_none() => Some((
                AskKind::Permission,
                "is waiting for input".to_string(),
                vec![],
            )),
            None => None,
        };
        // A permission notification while a question dialog is open belongs to the dialog.
        if let Some((kind, text, options)) = asked
            && !(kind == AskKind::Permission && existing == Some(AskKind::Dialog))
        {
            factory::dispatch_locked(
                g,
                &run_id,
                Event::AgentAsked {
                    pane_id: pane_id.to_string(),
                    kind,
                    text,
                    options,
                },
            );
        }
    } else if resumed && existing.is_some() {
        factory::dispatch_locked(
            g,
            &run_id,
            Event::AgentResumed {
                pane_id: pane_id.to_string(),
            },
        );
    }
    if idle {
        factory::dispatch_locked(
            g,
            &run_id,
            Event::PaneIdle {
                pane_id: pane_id.to_string(),
                last_message,
            },
        );
    }
    // The run notifies for a new question of this pane or when it turns "needs you"
    // (`factory::dispatch_locked`); otherwise (an orchestrator or reviewer ending its
    // turn, say) the generic notification still fires.
    let after = snapshot(g);
    let question_added = after.1.is_some() && after.1 != before.1;
    let became_needs_you = !before.0 && after.0;
    if !question_added && !became_needs_you {
        generic(g);
    }
}

/// The branch checked out in `path`, for in-place runs. Errors on a detached HEAD.
fn checked_out_branch(path: &std::path::Path) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .current_dir(path)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .stdin(std::process::Stdio::null())
        .output();
    let branch = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Ok(o) => {
            return Err(format!(
                "could not read the checked-out branch of {}: {}",
                path.display(),
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        Err(e) => return Err(format!("could not run git in {}: {e}", path.display())),
    };
    if branch.is_empty() || branch == "HEAD" {
        return Err(format!(
            "{} has no branch checked out (detached HEAD); check out a branch to work in place",
            path.display()
        ));
    }
    Ok(branch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn git(dir: &Path, args: &[&str]) {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    /// A temp repo on `feature` with one commit.
    fn repo_fixture(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let repo = std::env::temp_dir().join(format!(
            "mimir-inplace-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "feature"]);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            git(&repo, &["config", k, v]);
        }
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        repo
    }

    #[test]
    fn checked_out_branch_reads_branch() {
        let repo = repo_fixture("branch");
        assert_eq!(checked_out_branch(&repo), Ok("feature".to_string()));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn checked_out_branch_refuses_detached_head() {
        let repo = repo_fixture("detached");
        git(&repo, &["checkout", "-q", "--detach"]);
        let err = checked_out_branch(&repo).unwrap_err();
        assert!(err.contains("detached HEAD"), "{err}");
        let _ = std::fs::remove_dir_all(&repo);
    }
}
