//! The TUI client: connects to the daemon, renders sessions/panes, forwards input.
//!
//! Threads: an input thread reads crossterm events, a connection thread decodes daemon
//! messages; both feed one channel consumed by the event loop below. All state and key
//! handling lives in `app::App` (pure, unit-tested); rendering lives in `ui`.

mod app;
mod conn;
mod git;
mod input;
mod keymap;
mod palette;
mod runs;
mod sidebar;
mod sync;
mod term;
mod theme;
mod ui;
mod widgets;

pub(crate) use mimir_core::{config, factory, model, protocol};

use crate::config::Config;
use crate::protocol::{ClientMsg, ServerMsg};
use ratatui::crossterm::event::{self, Event as TermEvent};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub enum Event {
    Term(TermEvent),
    Server(Box<ServerMsg>),
    Disconnected,
}

/// Run the TUI. `focus` is a run, session or pane id to show first (`mimir --focus <id>`).
pub fn run(focus: Option<String>) -> anyhow::Result<()> {
    let config = Config::load();
    let (tx, rx) = mpsc::channel::<Event>();
    let mut conn = conn::Conn::connect(tx.clone())?;

    let agent_names = crate::config::AGENT_NAMES
        .iter()
        .copied()
        .map(String::from)
        .collect();
    let mut app = app::App::new(&config, agent_names);
    if let Some(id) = focus {
        // Applied once the first State arrives.
        app.set_focus_target(id);
    }

    let mut terminal = term::setup()?;
    let result = event_loop(&mut terminal, &mut app, &mut conn, tx, rx);
    // Persist where we left off before detaching.
    app.flush_ui();
    for m in app.outbox.drain(..) {
        let _ = conn.send(&m);
    }
    let _ = conn.flush();
    term::restore();
    result
}

fn event_loop(
    terminal: &mut term::Term,
    app: &mut app::App,
    conn: &mut conn::Conn,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
) -> anyhow::Result<()> {
    std::thread::Builder::new()
        .name("mimir-input".into())
        .spawn(move || {
            while let Ok(ev) = event::read() {
                if tx.send(Event::Term(ev)).is_err() {
                    break;
                }
            }
        })?;

    let size = terminal.size()?;
    conn.send(&ClientMsg::Hello {
        cols: size.width,
        rows: size.height,
    })?;
    app.set_term_size(size.width, size.height);

    loop {
        for m in app.outbox.drain(..) {
            conn.send(&m)?;
        }
        conn.flush()?;
        if app.quit {
            return Ok(());
        }
        // While the pane is in the middle of a synchronized update (DEC mode 2026, e.g.
        // fzf), hold the frame until the update ends or its safety cap passes.
        let now = Instant::now();
        let sync_until = app.pane_sync_pending(now);
        if sync_until.is_none() {
            term::draw(terminal, |f| ui::draw(f, app))?;
        }

        // Wait for the next event, then drain everything queued so bursts of PTY output
        // cause a single redraw.
        // Redraw faster while spinners/pulses/toasts are on screen.
        let wait = match sync_until {
            Some(deadline) => deadline.saturating_duration_since(now),
            None => Duration::from_millis(if app.animating() { 100 } else { 250 }),
        };
        let first = match rx.recv_timeout(wait) {
            Ok(ev) => ev,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                app.tick(Instant::now());
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let batch_start = Instant::now();
        handle_event(app, first)?;
        let deadline = batch_start + DRAIN_MAX;
        while let Ok(ev) = rx.try_recv() {
            handle_event(app, ev)?;
            if Instant::now() > deadline {
                break;
            }
        }
        // Programs often write one frame in several chunks (several socket messages).
        // After pane output, keep collecting until the output goes quiet for a moment
        // (or a frame's worth of time passes) so the frame isn't drawn half-done. Events
        // are still handled as they arrive; only the draw waits.
        if app.take_pane_output() {
            let until = batch_start + COALESCE_MAX;
            loop {
                let now = Instant::now();
                if now >= until {
                    break;
                }
                match rx.recv_timeout(COALESCE_QUIET.min(until - now)) {
                    Ok(ev) => handle_event(app, ev)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
            app.take_pane_output();
        }
        if let Some(text) = app.clipboard.take() {
            term::copy_to_clipboard(&text);
        }
        app.tick(Instant::now());
    }
}

/// How long to keep draining already-queued events into one batch.
const DRAIN_MAX: Duration = Duration::from_millis(8);
/// After pane output: draw once no more events arrived for this long…
const COALESCE_QUIET: Duration = Duration::from_millis(4);
/// …or this long after the batch started, whichever comes first.
const COALESCE_MAX: Duration = Duration::from_millis(16);

fn handle_event(app: &mut app::App, ev: Event) -> anyhow::Result<()> {
    match ev {
        Event::Term(TermEvent::Key(k)) => app.handle_key(k),
        Event::Term(TermEvent::Paste(s)) => app.handle_paste(&s),
        Event::Term(TermEvent::Mouse(m)) => app.handle_mouse(m),
        Event::Term(TermEvent::Resize(w, h)) => app.set_term_size(w, h),
        Event::Term(_) => {}
        Event::Server(m) => app.handle_server(*m),
        Event::Disconnected => anyhow::bail!("daemon connection closed"),
    }
    Ok(())
}
