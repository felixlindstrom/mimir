//! Spawning panes in PTYs. Each pane gets a reader thread (feeds the vt100 parser and
//! streams output to attached clients), a writer thread (input), and a waiter thread
//! (exit detection).

use super::dlog;
use super::server::{Inner, Shared, lock};
use super::{factory, hub};
use crate::agents::{self, LaunchCtx};
use crate::config::Paths;
use crate::model::{Id, PaneKind, Status, now_secs};
use crate::protocol::{ServerMsg, encode};
use mimir_core::factory::prompts;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::time::Instant;

pub const SCROLLBACK: usize = 5000;

/// Runtime of one pane. Kept after the child exits (so its last screen is still visible)
/// until the pane is closed, restarted or archived.
pub struct PaneRt {
    pub master: Box<dyn MasterPty + Send>,
    pub input: Option<mpsc::Sender<Vec<u8>>>,
    pub killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    pub parser: vt100::Parser<crate::termquery::QueryReplies>,
    pub generation: u64,
    /// Status comes from agent hooks; don't guess from output activity.
    pub hooked: bool,
    pub alive: bool,
    pub last_output: Instant,
    /// The agent has reported (a hook) since it was spawned or last typed a prompt, so it
    /// is at its input box. Always true for panes without hooks.
    pub ready: bool,
    /// Spawned with an initial prompt: its SessionStart doesn't make it ready, the turn
    /// for that prompt follows.
    pub boot_prompt: bool,
    /// The user typed text into the agent's input box that isn't submitted yet
    /// (`hub::draft_after`). Holds back messages mimir would type into a hub's pane.
    pub draft: bool,
    /// When the process was started (unix secs).
    pub started: u64,
    /// The status before the agent started waiting for input.
    pub before_wait: Status,
}

impl PaneRt {
    /// A live, hooked, ready pane without a process; what is typed into it arrives at the
    /// receiver.
    #[cfg(test)]
    pub(crate) fn for_test() -> (PaneRt, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize::default())
            .unwrap();
        let size = NonZeroU16::new(24).unwrap();
        let rt = PaneRt {
            master: pair.master,
            input: Some(tx),
            killer: None,
            parser: vt100::Parser::new_with_callbacks(
                size,
                size,
                0,
                crate::termquery::QueryReplies::default(),
            ),
            generation: 1,
            hooked: true,
            alive: true,
            last_output: Instant::now(),
            ready: true,
            boot_prompt: false,
            draft: false,
            started: 0,
            before_wait: Status::Idle,
        };
        (rt, rx)
    }
    /// A prompt was just typed: a hooked agent isn't ready for another until its next hook.
    pub fn await_hook(&mut self) {
        self.ready = self.ready && !self.hooked;
    }
    pub fn kill(&mut self) {
        self.input = None;
        if let Some(mut k) = self.killer.take() {
            let _ = k.kill();
        }
        self.alive = false;
    }
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        if let (Some(r), Some(c)) = (NonZeroU16::new(rows), NonZeroU16::new(cols)) {
            self.parser.set_size(r, c);
        }
    }
}

/// Bytes that, fed into a fresh parser of the same size (and `SCROLLBACK` capacity),
/// reproduce `screen`'s scrollback (oldest first, with colors and line wraps) followed by
/// its exact visible state. Sent as the attach snapshot so clients can scroll back at once.
///
/// The scrollback is drawn page by page at real screen positions (on a clone, so the live
/// parser is untouched), and each page's lines are pushed off the top with LFs at the
/// bottom row. Pages advance by `rows - 1` so the row after the last pushed one is still
/// drawn, which keeps that line's wrapped flag. On the alternate screen the primary
/// screen and scrollback are left out: the snapshot switches to the alternate screen
/// (`state_formatted` doesn't carry that mode) and draws its visible state.
pub fn snapshot(screen: &vt100::Screen) -> Vec<u8> {
    let total = screen.scrollback_len();
    let (rows, _) = screen.size();
    let rows = rows.get();
    if screen.alternate_screen() {
        return format!("\x1b[?1049h{}", screen.state_formatted()).into_bytes();
    }
    if total == 0 {
        return screen.state_formatted().into_bytes();
    }
    let step = usize::from(rows).saturating_sub(1).max(1);
    let mut page = screen.clone();
    let mut out = String::new();
    let mut start = 0;
    while start < total {
        // Shows scrollback lines start.. at the top of the screen.
        page.set_scrollback(total - start);
        out.push_str(&page.contents_formatted());
        let push = step.min(total - start);
        out.push_str(&format!("\x1b[m\x1b[{rows};1H"));
        out.push_str(&"\n".repeat(push));
        start += push;
    }
    out.push_str(&screen.state_formatted());
    out.into_bytes()
}

/// Run `f`, turning a panic into `None` so an adapter bug can't take the daemon down.
pub fn guard<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(_) => {
            dlog!("panic caught in {what}");
            None
        }
    }
}

fn nz(v: u16) -> u16 {
    v.max(1)
}

/// (Re)spawn the process for `pane_id`. Kills any previous process of that pane.
/// On failure the pane is marked Exited and the error is returned.
pub fn spawn(shared: &Shared, g: &mut Inner, pane_id: &str) -> anyhow::Result<()> {
    if let Some(mut old) = g.panes.remove(pane_id) {
        old.kill();
    }
    let res = spawn_inner(shared, g, pane_id);
    if let Err(e) = &res {
        dlog!("spawn pane {pane_id} failed: {e:#}");
        if let Some((s, i)) = g.state.find_pane_mut(pane_id) {
            s.panes[i].status = Status::Exited;
        }
    }
    res
}

fn spawn_inner(shared: &Shared, g: &mut Inner, pane_id: &str) -> anyhow::Result<()> {
    let (session_id, pane) = {
        let s = g
            .state
            .sessions
            .iter()
            .find(|s| s.panes.iter().any(|p| p.id == pane_id))
            .ok_or_else(|| anyhow::anyhow!("no such pane {pane_id}"))?;
        let p = s.panes.iter().find(|p| p.id == pane_id).unwrap();
        (s.id.clone(), p.clone())
    };
    if !pane.cwd.is_dir() {
        anyhow::bail!("working directory {} does not exist", pane.cwd.display());
    }
    let socket = Paths::socket();
    let exe = Paths::mimir_exe();
    // Factory run panes get their role's system prompt and permissions on every (re)start.
    let run_role = g
        .state
        .run_for_pane(pane_id)
        .map(|(r, role)| (r.id.clone(), role));
    // So do the agents of a hub; any other pane launches without either.
    let hub_launch = match &run_role {
        Some(_) => None,
        None => hub::launch(g, pane_id),
    };
    let initial_prompt = g.factory.pending_prompts.remove(pane_id);
    let boot_prompt = initial_prompt.is_some();

    let (mut cmd, hooked) = match &pane.kind {
        PaneKind::Agent {
            agent,
            agent_session_id,
        } => {
            let adapter = guard("agents::adapter", || agents::adapter(agent))
                .flatten()
                .ok_or_else(|| anyhow::anyhow!("unknown or unavailable agent '{agent}'"))?;
            let system_prompt = run_role
                .as_ref()
                .map(|(_, role)| prompts::system_prompt(*role))
                .or_else(|| hub_launch.as_ref().map(|h| h.system_prompt.clone()));
            let permission_mode = run_role
                .as_ref()
                .map(|(_, role)| factory::permission_mode(&g.config, *role))
                .or_else(|| hub_launch.as_ref().and_then(|h| h.permission_mode.clone()));
            let model = g
                .state
                .run_for_pane(pane_id)
                .and_then(|(r, _)| factory::model(&g.config, r, pane_id))
                .or_else(|| hub_launch.as_ref().and_then(|h| h.model.clone()));
            let effort = g
                .state
                .run_for_pane(pane_id)
                .and_then(|(r, _)| factory::effort(&g.config, r, pane_id))
                .or_else(|| hub_launch.as_ref().and_then(|h| h.effort.clone()));
            let lean_mcp = (run_role.is_some() && g.config.factory.lean_agents)
                .then_some(g.config.factory.agent_mcp.as_slice());
            let ctx = LaunchCtx {
                pane_id,
                session_id: &session_id,
                cwd: &pane.cwd,
                mimir_exe: &exe,
                resume_id: agent_session_id.as_deref(),
                config: &g.config,
                system_prompt: system_prompt.as_deref(),
                initial_prompt: initial_prompt.as_deref(),
                permission_mode: permission_mode.as_deref(),
                model: model.as_deref(),
                effort: effort.as_deref(),
                lean_mcp,
                allowed_tools: run_role
                    .as_ref()
                    .map(|(_, role)| factory::allowed_tools(*role))
                    .or_else(|| hub_launch.as_ref().map(|_| hub::ALLOWED_TOOLS))
                    .unwrap_or(&[]),
            };
            let cmd = guard("adapter.command", || adapter.command(&ctx))
                .ok_or_else(|| anyhow::anyhow!("agent adapter '{agent}' panicked"))??;
            let hooked = guard("adapter.has_hooks", || adapter.has_hooks()).unwrap_or(false);
            (cmd, hooked)
        }
        PaneKind::Shell => {
            let shell = g.config.shell();
            let mut cmd = CommandBuilder::new(&shell);
            if let Some(c) = &pane.command {
                // Run the command, then fall back to an interactive shell.
                cmd.args(["-c", &format!("{c}; exec {shell}")]);
            }
            (cmd, false)
        }
    };
    cmd.cwd(&pane.cwd);
    cmd.env("MIMIR_PANE_ID", pane_id);
    cmd.env("MIMIR_SESSION_ID", &session_id);
    cmd.env("MIMIR_SOCKET", &socket);
    cmd.env("TERM", "xterm-256color");
    if let Some((run_id, role)) = &run_role {
        cmd.env("MIMIR_RUN_ID", run_id);
        cmd.env("MIMIR_ROLE", role.label());
    }
    if let Some(h) = &hub_launch {
        cmd.env("MIMIR_HUB_ID", &h.session_id);
        cmd.env("MIMIR_ROLE", h.role.label());
    }
    if run_role.is_some() || hub_launch.is_some() {
        // The hook auto-allows worker edits inside this directory (see hook::auto_allow).
        cmd.env("MIMIR_WORKTREE", &pane.cwd);
        // So agents can call `mimir report`/`mimir hub` even when mimir isn't installed on PATH.
        if let Some(dir) = exe.parent() {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let mut dirs = vec![dir.to_path_buf()];
            dirs.extend(std::env::split_paths(&path));
            if let Ok(joined) = std::env::join_paths(dirs) {
                cmd.env("PATH", joined);
            }
        }
    }

    let (cols, rows) = (nz(g.size.0), nz(g.size.1));
    let pair = portable_pty::native_pty_system().openpty(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    })?;
    let mut child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);
    let killer = child.clone_killer();
    let mut reader = pair.master.try_clone_reader()?;
    let mut writer = pair.master.take_writer()?;

    g.next_gen += 1;
    let generation = g.next_gen;
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();

    // Writer thread: ends when the sender is dropped (pane killed/closed).
    std::thread::Builder::new()
        .name(format!("pty-w-{pane_id}"))
        .spawn(move || {
            for buf in in_rx {
                if writer.write_all(&buf).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        })?;

    // Reader thread.
    {
        let shared = shared.clone();
        let pid: Id = pane_id.to_string();
        std::thread::Builder::new()
            .name(format!("pty-r-{pane_id}"))
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    let n = match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let mut g = lock(&shared);
                    on_output(&mut g, &pid, generation, &buf[..n]);
                }
            })?;
    }

    // Waiter thread.
    {
        let shared = shared.clone();
        let pid: Id = pane_id.to_string();
        std::thread::Builder::new()
            .name(format!("pty-x-{pane_id}"))
            .spawn(move || {
                let status = child.wait();
                dlog!("pane {pid} exited: {status:?}");
                let mut g = lock(&shared);
                let current = g.panes.get(&pid).map(|rt| rt.generation) == Some(generation);
                if !current {
                    return;
                }
                if let Some(rt) = g.panes.get_mut(&pid) {
                    rt.alive = false;
                    rt.input = None;
                    rt.killer = None;
                }
                if let Some((s, i)) = g.state.find_pane_mut(&pid)
                    && s.panes[i].status != Status::Exited
                {
                    s.panes[i].status = Status::Exited;
                    g.changed();
                }
                // A factory agent that exits on its own (crash, /exit) can't report done.
                if let Some(run_id) = g.state.run_for_pane(&pid).map(|(r, _)| r.id.clone()) {
                    factory::dispatch_locked(
                        &mut g,
                        &run_id,
                        factory::Event::PaneIdle {
                            pane_id: pid.clone(),
                            last_message: None,
                        },
                    );
                }
                hub::on_exit(&mut g, &pid);
            })?;
    }

    g.panes.insert(
        pane_id.to_string(),
        PaneRt {
            master: pair.master,
            input: Some(in_tx),
            killer: Some(killer),
            parser: vt100::Parser::new_with_callbacks(
                NonZeroU16::new(rows).unwrap(),
                NonZeroU16::new(cols).unwrap(),
                SCROLLBACK,
                crate::termquery::QueryReplies::default(),
            ),
            generation,
            hooked,
            alive: true,
            last_output: Instant::now(),
            ready: !hooked,
            boot_prompt,
            draft: false,
            started: now_secs(),
            before_wait: Status::Idle,
        },
    );
    if let Some((s, i)) = g.state.find_pane_mut(pane_id) {
        s.panes[i].status = Status::Idle;
        s.panes[i].last_output = now_secs();
    }
    dlog!(
        "spawned pane {pane_id} ({:?}) in {}",
        pane.kind,
        pane.cwd.display()
    );
    Ok(())
}

/// Called with the lock held for each chunk of PTY output.
fn on_output(g: &mut Inner, pane_id: &str, generation: u64, data: &[u8]) {
    let Some(rt) = g.panes.get_mut(pane_id) else {
        return;
    };
    if rt.generation != generation {
        return;
    }
    rt.parser.process(data);
    // Answer terminal queries (cursor position, device attributes, ...) from the program.
    let replies = rt.parser.callbacks_mut().take();
    if !replies.is_empty()
        && let Some(tx) = &rt.input
    {
        let _ = tx.send(replies);
    }
    rt.last_output = Instant::now();
    let hooked = rt.hooked;

    let line = encode(&ServerMsg::Output {
        pane_id: pane_id.to_string(),
        data: data.to_vec(),
    });
    for c in g.clients.values() {
        if c.attached.as_deref() == Some(pane_id) {
            let _ = c.tx.send(line.clone());
        }
    }

    // Output-activity status fallback for panes without hooks.
    let mut changed = false;
    if let Some((s, i)) = g.state.find_pane_mut(pane_id) {
        let p = &mut s.panes[i];
        p.last_output = now_secs();
        if !hooked && p.status == Status::Idle {
            p.status = Status::Working;
            changed = true;
        }
        // A factory or hub agent stuck at Claude's folder-trust screen sends no hooks yet: spot
        // it on screen so the run shows "needs you". Answering it starts the agent, whose
        // hooks then take over the status.
        let managed =
            s.run_id.is_some() || s.hub.as_ref().is_some_and(|h| h.role_of(pane_id).is_some());
        let fresh = matches!(
            &p.kind,
            PaneKind::Agent {
                agent_session_id: None,
                ..
            }
        );
        if managed && fresh && p.status != Status::Waiting {
            let screen = rt.parser.screen().contents();
            if super::factory::is_trust_prompt(&screen) {
                p.status = Status::Waiting;
                changed = true;
            }
        }
    }
    if changed {
        g.changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: u16 = 24;
    const COLS: u16 = 80;

    fn parser() -> vt100::Parser {
        vt100::Parser::new(
            NonZeroU16::new(ROWS).unwrap(),
            NonZeroU16::new(COLS).unwrap(),
            SCROLLBACK,
        )
    }

    /// `n` numbered lines: some colored, one wrapping past 80 cols, one with wide chars.
    fn feed_lines(p: &mut vt100::Parser, n: usize) {
        for i in 0..n {
            let line = match i % 7 {
                1 => format!("\x1b[31;1mred {i}\x1b[m plain"),
                3 => format!("long {i} {}", "x".repeat(150)),
                5 => format!("wide {i} 日本語テキスト \x1b[44mbg\x1b[m"),
                _ => format!("line {i}"),
            };
            p.process(line.as_bytes());
            p.process(b"\r\n");
        }
        p.process(b"\x1b[32mprompt> \x1b[4mtyped");
    }

    fn assert_round_trip(src: &mut vt100::Parser) {
        let bytes = snapshot(src.screen());
        let mut dst = parser();
        dst.process(&bytes);
        let (s, d) = (src.screen_mut(), dst.screen_mut());
        assert_eq!(d.scrollback_len(), s.scrollback_len());
        assert_eq!(d.alternate_screen(), s.alternate_screen());
        assert_eq!(d.cursor_position(), s.cursor_position());
        assert_eq!(d.contents_formatted(), s.contents_formatted());
        assert_eq!(d.state_formatted(), s.state_formatted());
        for off in 0..=s.scrollback_len() {
            s.set_scrollback(off);
            d.set_scrollback(off);
            assert_eq!(d.contents(), s.contents(), "contents at offset {off}");
            let sr: Vec<_> = s.rows_formatted(0, COLS).collect();
            let dr: Vec<_> = d.rows_formatted(0, COLS).collect();
            assert_eq!(dr, sr, "rows at offset {off}");
        }
        s.set_scrollback(0);
    }

    #[test]
    fn snapshot_round_trips_scrollback() {
        let mut p = parser();
        feed_lines(&mut p, 100);
        assert!(p.screen().scrollback_len() > 0);
        assert_round_trip(&mut p);
    }

    #[test]
    fn snapshot_partial_last_page() {
        for n in [25, 37, 47, 48, 49] {
            let mut p = parser();
            feed_lines(&mut p, n);
            assert_round_trip(&mut p);
        }
    }

    #[test]
    fn snapshot_without_scrollback_is_state() {
        let mut p = parser();
        feed_lines(&mut p, 5);
        assert_eq!(p.screen().scrollback_len(), 0);
        assert_eq!(
            snapshot(p.screen()),
            p.screen().state_formatted().into_bytes()
        );
    }

    #[test]
    fn snapshot_alternate_screen() {
        let mut p = parser();
        feed_lines(&mut p, 60);
        p.process(b"\x1b[?1049h\x1b[H\x1b[2J\x1b[35mfull screen app\x1b[5;10H");
        let mut dst = parser();
        dst.process(&snapshot(p.screen()));
        assert!(dst.screen().alternate_screen());
        assert_eq!(dst.screen().state_formatted(), p.screen().state_formatted());
        assert_eq!(dst.screen().cursor_position(), (4, 9));
    }
}
