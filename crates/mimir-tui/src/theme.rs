//! The colour palette (truecolor) and shared styles.
//!
//! Amber means "needs you" / primary action, blue means running / focused, coral means
//! blocking / rework / destructive.

use crate::factory::{CheckState, Run, Severity, Stage, WorkerStatus};
use crate::model::Status;
use ratatui::style::{Color, Modifier, Style};

pub const BG: Color = Color::Rgb(0x0D, 0x11, 0x17);
pub const SIDEBAR: Color = Color::Rgb(0x10, 0x15, 0x1C);
pub const SURFACE: Color = Color::Rgb(0x15, 0x1B, 0x23);
pub const RAISED: Color = Color::Rgb(0x1C, 0x24, 0x30);
pub const BORDER: Color = Color::Rgb(0x2A, 0x33, 0x40);
pub const TEXT: Color = Color::Rgb(0xE6, 0xED, 0xF3);
pub const MUTED: Color = Color::Rgb(0x9A, 0xA6, 0xB2);
pub const AMBER: Color = Color::Rgb(0xF2, 0xA5, 0x41);
pub const BLUE: Color = Color::Rgb(0x79, 0xB8, 0xFF);
/// Stuck: blocked on you, e.g. waiting for input or an override.
pub const RED: Color = Color::Rgb(0xF8, 0x51, 0x49);
pub const CORAL: Color = Color::Rgb(0xFF, 0x90, 0x70);
/// Used sparingly: passing checks and added lines.
pub const GREEN: Color = Color::Rgb(0x7E, 0xE7, 0x87);
/// Very dim text (finished things, separators).
pub const DIM: Color = Color::Rgb(0x5C, 0x67, 0x73);
/// Background of the selected sidebar row: blue-tinted and clearly brighter than RAISED.
pub const SELECTED_BG: Color = Color::Rgb(0x1F, 0x30, 0x47);
/// Drop shadow behind popups.
pub const SHADOW: Color = Color::Rgb(0x05, 0x07, 0x0A);
pub const PURPLE: Color = Color::Rgb(0xD2, 0xA8, 0xFF);
pub const CYAN: Color = Color::Rgb(0x56, 0xD4, 0xDD);
/// How far the sidebar's text is blended into its background while the keys are elsewhere.
pub const SIDEBAR_AWAY_DIM: f32 = 0.4;
/// Left accent bar of the selected row / toasts.
pub const ACCENT_BAR: &str = "▌";

/// Linear blend of two truecolor values (`t` = 0 gives `a`, 1 gives `b`). Non-RGB colours
/// are returned unchanged (`a` below the midpoint, `b` above).
pub fn mix(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
            let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
            Color::Rgb(l(r1, r2), l(g1, g2), l(b1, b2))
        }
        _ if t < 0.5 => a,
        _ => b,
    }
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Braille spinner frame (`frame` advances every 100ms).
pub fn spinner(frame: u64) -> &'static str {
    SPINNER[(frame % SPINNER.len() as u64) as usize]
}

/// Slowly pulsing amber for things that need you (~1.2s period).
pub fn pulse(frame: u64) -> Color {
    pulse_of(AMBER, frame)
}

/// `pulse` for an arbitrary colour: mixes `c` toward the background.
pub fn pulse_of(c: Color, frame: u64) -> Color {
    let phase = (frame % 12) as f32 / 12.0;
    let t = 0.5 - 0.5 * (phase * std::f32::consts::TAU).cos();
    mix(c, BG, t * 0.45)
}

pub fn text() -> Style {
    Style::default().fg(TEXT)
}
pub fn muted() -> Style {
    Style::default().fg(MUTED)
}
pub fn dim() -> Style {
    Style::default().fg(DIM)
}
pub fn bold(c: Color) -> Style {
    Style::default().fg(c).add_modifier(Modifier::BOLD)
}
/// A key chip, e.g. `[X]`.
pub fn kbd() -> Style {
    Style::default()
        .fg(TEXT)
        .bg(RAISED)
        .add_modifier(Modifier::BOLD)
}
/// Background of the selected row / focused card.
pub fn selected() -> Style {
    Style::default().bg(RAISED)
}

/// Attention colour of a run that needs you: red when stuck, amber for a routine decision.
pub fn alert_color(r: &Run) -> Color {
    if r.stuck() { RED } else { AMBER }
}

/// Colour of a run's status dot and label.
pub fn run_color(r: &Run) -> Color {
    if r.stuck() {
        return RED;
    }
    if r.needs_you() {
        return AMBER;
    }
    match r.stage {
        _ if r.paused => MUTED,
        Stage::Queued => MUTED,
        Stage::Done => GREEN,
        Stage::Failed => CORAL,
        Stage::Discarded => DIM,
        _ => BLUE,
    }
}

/// Status glyph and colour for a run: a pulsing `◆` when it needs you, a spinner while
/// it runs.
pub fn run_dot(r: &Run, frame: u64) -> (&'static str, Color) {
    if r.needs_you() {
        ("◆", pulse_of(alert_color(r), frame))
    } else if r.stage == Stage::Done {
        ("✓", GREEN)
    } else if r.stage.is_finished() {
        ("×", run_color(r))
    } else if r.stage == Stage::Queued || r.paused {
        ("○", run_color(r))
    } else {
        (spinner(frame), run_color(r))
    }
}

/// Is the run actively doing something (spinner-worthy)?
pub fn run_active(r: &Run) -> bool {
    !r.needs_you() && !r.stage.is_finished() && r.stage != Stage::Queued && !r.paused
}

/// Style of a pane status dot (amber = needs you).
pub fn status_style(s: Status) -> Style {
    match s {
        Status::Waiting => bold(RED),
        Status::Working => Style::default().fg(BLUE),
        Status::Idle => dim(),
        Status::Exited => Style::default().fg(CORAL),
    }
}

/// Pane status glyph and style, animated: spinner while working, pulsing when waiting.
pub fn status_dot(s: Status, frame: u64) -> (&'static str, Style) {
    match s {
        Status::Working => (spinner(frame), status_style(s)),
        Status::Waiting => ("◆", bold(pulse_of(RED, frame))),
        _ => (s.dot(), status_style(s)),
    }
}

/// Bar colour of a stage in the timeline.
pub fn stage_color(s: Stage) -> Color {
    match s {
        Stage::Queued => DIM,
        Stage::Intake => Color::Rgb(0xB3, 0x92, 0xF0),
        Stage::Plan => CYAN,
        Stage::Build => BLUE,
        Stage::Review => PURPLE,
        Stage::Gate => AMBER,
        Stage::Done => GREEN,
        Stage::Failed => CORAL,
        Stage::Discarded => DIM,
    }
}

pub fn severity_color(s: Severity) -> Color {
    match s {
        Severity::Blocking => CORAL,
        Severity::Nit => MUTED,
    }
}

pub fn worker_color(s: WorkerStatus) -> Color {
    match s {
        WorkerStatus::Starting => MUTED,
        WorkerStatus::Working => BLUE,
        WorkerStatus::Stalled => AMBER,
        WorkerStatus::Rework => CORAL,
        WorkerStatus::Done => GREEN,
        WorkerStatus::Stopped => DIM,
    }
}

pub fn worker_label(s: WorkerStatus) -> &'static str {
    match s {
        WorkerStatus::Starting => "starting",
        WorkerStatus::Working => "working",
        WorkerStatus::Stalled => "needs you",
        WorkerStatus::Rework => "rework",
        WorkerStatus::Done => "done",
        WorkerStatus::Stopped => "stopped",
    }
}

/// Icon and colour of a gate check (running checks spin).
pub fn check_icon(s: CheckState, frame: u64) -> (&'static str, Color) {
    match s {
        CheckState::Pending => ("◌", MUTED),
        CheckState::Running => (spinner(frame), BLUE),
        CheckState::Pass => ("✓", GREEN),
        CheckState::Warn => ("!", AMBER),
        CheckState::Fail => ("✗", CORAL),
        CheckState::Skipped => ("–", DIM),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_endpoints_and_midpoint() {
        let a = Color::Rgb(0, 100, 200);
        let b = Color::Rgb(200, 0, 100);
        assert_eq!(mix(a, b, 0.0), a);
        assert_eq!(mix(a, b, 1.0), b);
        assert_eq!(mix(a, b, 0.5), Color::Rgb(100, 50, 150));
        assert_eq!(mix(a, b, 7.0), b);
        assert_eq!(mix(Color::Red, b, 0.2), Color::Red);
    }

    #[test]
    fn spinner_cycles_and_pulse_stays_amberish() {
        assert_eq!(spinner(0), spinner(10));
        assert_ne!(spinner(0), spinner(1));
        assert_eq!(pulse(0), AMBER);
        assert_ne!(pulse(6), AMBER);
        assert_eq!(pulse_of(RED, 0), RED);
        assert_ne!(pulse_of(RED, 6), RED);
    }

    #[test]
    fn run_color_red_when_stuck_amber_for_gate() {
        use mimir_core::factory::Blocker;
        let mut r = Run::new("abcdef".into(), "p".into(), "x".into());
        r.set_stage(Stage::Review, 1);
        r.blocker = Some(Blocker::Escalation);
        assert_eq!(run_color(&r), RED);
        r.blocker = Some(Blocker::Gate);
        assert_eq!(run_color(&r), AMBER);
    }
}
