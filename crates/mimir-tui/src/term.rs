//! Terminal setup/teardown (raw mode, alternate screen, bracketed paste, mouse, keyboard
//! enhancement), incl. on panic.

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::{
    cursor,
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement,
    },
};
use std::io::{Stdout, Write, stdout};
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether we pushed keyboard enhancement flags (and must pop them on exit).
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

/// Report button presses (incl. the wheel) and drags in SGR encoding. Unlike crossterm's
/// `EnableMouseCapture` this skips plain motion, so moving the mouse causes no redraws.
const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h";
const MOUSE_OFF: &[u8] = b"\x1b[?1006l\x1b[?1002l\x1b[?1000l";

pub type Term = Terminal<CrosstermBackend<Stdout>>;

pub fn setup() -> anyhow::Result<Term> {
    install_panic_hook();
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    stdout().write_all(MOUSE_ON)?;
    // Ask for unambiguous key reports (kitty protocol) so modified keys such as Shift+Enter
    // are distinguishable. Terminals without support keep sending legacy sequences.
    if supports_keyboard_enhancement().unwrap_or(false) {
        execute!(
            stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        KEYBOARD_ENHANCED.store(true, Ordering::Relaxed);
    }
    stdout().flush()?;
    let mut t = Terminal::new(CrosstermBackend::new(stdout()))?;
    t.clear()?;
    Ok(t)
}

/// Draw a frame inside a synchronized update, so the host terminal shows it at once
/// instead of painting it as it arrives. Terminals without support ignore the markers.
pub fn draw(t: &mut Term, render: impl FnOnce(&mut ratatui::Frame)) -> std::io::Result<()> {
    queue!(t.backend_mut(), BeginSynchronizedUpdate)?;
    let drawn = t.draw(render).map(|_| ());
    // End the update even if drawing failed, so the host terminal doesn't stay frozen.
    queue!(t.backend_mut(), EndSynchronizedUpdate)?;
    t.backend_mut().flush()?;
    drawn
}

pub fn restore() {
    if KEYBOARD_ENHANCED.swap(false, Ordering::Relaxed) {
        let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = stdout().write_all(MOUSE_OFF);
    let _ = execute!(
        stdout(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        cursor::Show
    );
    let _ = disable_raw_mode();
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        prev(info);
    }));
}

/// Put `text` on the system clipboard. Sends OSC 52 (works in most terminals, also over
/// SSH) and, because some terminals ignore OSC 52 (e.g. GNOME Terminal), also pipes it
/// to the first local clipboard tool that starts.
pub fn copy_to_clipboard(text: &str) {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = stdout();
    let _ = write!(out, "\x1b]52;c;{b64}\x07");
    let _ = out.flush();

    let tools: &[&[&str]] = if cfg!(target_os = "macos") {
        &[&["pbcopy"]]
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[&["wl-copy"]]
    } else if std::env::var_os("DISPLAY").is_some() {
        &[
            &["xclip", "-selection", "clipboard"],
            &["xsel", "--clipboard", "--input"],
        ]
    } else {
        &[]
    };
    for tool in tools {
        use std::process::{Command, Stdio};
        let child = Command::new(tool[0])
            .args(&tool[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            // Reap it without blocking the UI (xclip stays around to serve the selection).
            std::thread::spawn(move || child.wait());
            return;
        }
    }
}
