//! Tracks DEC mode 2026 (synchronized output) in the attached pane's output stream.
//!
//! Programs such as fzf wrap each frame in `CSI ?2026h` … `CSI ?2026l`; while a frame is
//! open we hold off drawing so the pane never shows half of one. Only tracks the mode:
//! terminal queries are answered by the daemon, which owns the PTY.

use std::time::{Duration, Instant};

/// How long a synchronized update may hold back drawing before we draw anyway (a program
/// that never ends its update must not freeze the pane).
pub const SYNC_CAP: Duration = Duration::from_millis(150);

const MODE_SYNC: u16 = 2026;

#[derive(Debug, Default)]
pub struct SyncTracker {
    /// When the current synchronized update began (None = not in one).
    pub synced_since: Option<Instant>,
}

impl SyncTracker {
    /// The time drawing may resume at, while inside a synchronized update.
    pub fn deadline(&self) -> Option<Instant> {
        self.synced_since.map(|t| t + SYNC_CAP)
    }
}

impl vt100::Callbacks for SyncTracker {
    fn unhandled_csi(
        &mut self,
        _: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i1 != Some(b'?') || !params.iter().any(|p| *p == [MODE_SYNC]) {
            return;
        }
        match c {
            'h' => {
                self.synced_since.get_or_insert_with(Instant::now);
            }
            'l' => self.synced_since = None,
            _ => {}
        }
    }
}
