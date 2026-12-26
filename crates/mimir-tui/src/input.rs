//! Translate crossterm key/paste events into the bytes a terminal would send to a PTY.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// xterm modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
fn mod_param(m: KeyModifiers) -> u8 {
    1 + m.contains(KeyModifiers::SHIFT) as u8
        + 2 * m.contains(KeyModifiers::ALT) as u8
        + 4 * m.contains(KeyModifiers::CONTROL) as u8
}

/// Encode a key press. `app_cursor` is DECCKM (application cursor keys) of the target screen.
pub fn encode_key(ev: &KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let m = ev.modifiers;
    let ctrl = m.contains(KeyModifiers::CONTROL);
    let alt = m.contains(KeyModifiers::ALT);
    let has_mods = m.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL);
    let mp = mod_param(m);

    // Cursor-style keys: ESC [ X, ESC O X (app mode), or ESC [ 1 ; m X with modifiers.
    let cursor = |c: char| -> Vec<u8> {
        if has_mods {
            format!("\x1b[1;{mp}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    // Tilde keys: ESC [ n ~ or ESC [ n ; m ~.
    let tilde = |n: u8| -> Vec<u8> {
        if has_mods {
            format!("\x1b[{n};{mp}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };
    let with_alt = |mut b: Vec<u8>| -> Vec<u8> {
        if alt {
            b.insert(0, 0x1b);
        }
        b
    };

    let bytes = match ev.code {
        KeyCode::Char(c) => {
            if ctrl {
                let b = match c {
                    'a'..='z' => c as u8 - b'a' + 1,
                    'A'..='Z' => c as u8 - b'A' + 1,
                    ' ' | '@' | '2' => 0,
                    '[' | '3' => 0x1b,
                    '\\' | '4' => 0x1c,
                    ']' | '5' => 0x1d,
                    '^' | '6' => 0x1e,
                    '_' | '7' | '/' => 0x1f,
                    '?' | '8' => 0x7f,
                    _ => return None,
                };
                with_alt(vec![b])
            } else {
                let mut buf = [0u8; 4];
                with_alt(c.encode_utf8(&mut buf).as_bytes().to_vec())
            }
        }
        KeyCode::Null => with_alt(vec![0]),
        // Shift+Enter: send what Alt+Enter sends (ESC CR). Agents like Claude Code read it
        // as "insert newline"; there's no portable plain-terminal encoding for Shift+Enter.
        KeyCode::Enter if m.contains(KeyModifiers::SHIFT) && !ctrl => b"\x1b\r".to_vec(),
        KeyCode::Enter => with_alt(vec![b'\r']),
        KeyCode::Backspace => with_alt(vec![if ctrl { 0x08 } else { 0x7f }]),
        KeyCode::Tab => with_alt(vec![b'\t']),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => with_alt(vec![0x1b]),
        KeyCode::Up => cursor('A'),
        KeyCode::Down => cursor('B'),
        KeyCode::Right => cursor('C'),
        KeyCode::Left => cursor('D'),
        KeyCode::Home => cursor('H'),
        KeyCode::End => cursor('F'),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::F(n @ 1..=4) => {
            let c = (b'P' + n - 1) as char;
            if has_mods {
                format!("\x1b[1;{mp}{c}").into_bytes()
            } else {
                format!("\x1bO{c}").into_bytes()
            }
        }
        KeyCode::F(n) => {
            let code = match n {
                5 => 15,
                6 => 17,
                7 => 18,
                8 => 19,
                9 => 20,
                10 => 21,
                11 => 23,
                12 => 24,
                _ => return None,
            };
            tilde(code)
        }
        _ => return None,
    };
    Some(bytes)
}

/// Encode pasted text. Newlines become CR (as a terminal would send them).
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    let mut out = Vec::with_capacity(text.len() + 12);
    if bracketed {
        out.extend_from_slice(b"\x1b[200~");
    }
    out.extend_from_slice(text.as_bytes());
    if bracketed {
        out.extend_from_slice(b"\x1b[201~");
    }
    out
}

/// Encode a mouse-wheel tick for a pane app that enabled mouse reporting. `col`/`row` are
/// 0-based within the pane. Returns None if the position can't be represented.
pub fn encode_wheel(
    up: bool,
    col: u16,
    row: u16,
    enc: vt100::MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    let b: u32 = if up { 64 } else { 65 };
    let (x, y) = (col as u32 + 1, row as u32 + 1);
    match enc {
        vt100::MouseProtocolEncoding::Sgr => Some(format!("\x1b[<{b};{x};{y}M").into_bytes()),
        vt100::MouseProtocolEncoding::Default => {
            let byte = |v: u32| u8::try_from(32 + v).ok();
            Some(vec![0x1b, b'[', b'M', byte(b)?, byte(x)?, byte(y)?])
        }
        vt100::MouseProtocolEncoding::Utf8 => {
            let mut out = b"\x1b[M".to_vec();
            for v in [b, x, y] {
                let mut buf = [0u8; 4];
                out.extend_from_slice(char::from_u32(32 + v)?.encode_utf8(&mut buf).as_bytes());
            }
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel() {
        use vt100::MouseProtocolEncoding as E;
        assert_eq!(encode_wheel(true, 0, 0, E::Sgr).unwrap(), b"\x1b[<64;1;1M");
        assert_eq!(
            encode_wheel(false, 9, 4, E::Sgr).unwrap(),
            b"\x1b[<65;10;5M"
        );
        assert_eq!(
            encode_wheel(true, 0, 0, E::Default).unwrap(),
            b"\x1b[M\x60\x21\x21"
        );
        assert!(encode_wheel(true, 300, 0, E::Default).is_none());
    }

    fn k(code: KeyCode, m: KeyModifiers) -> Option<Vec<u8>> {
        encode_key(&KeyEvent::new(code, m), false)
    }
    const N: KeyModifiers = KeyModifiers::NONE;

    #[test]
    fn chars_and_controls() {
        assert_eq!(k(KeyCode::Char('a'), N).unwrap(), b"a");
        assert_eq!(k(KeyCode::Char('é'), N).unwrap(), "é".as_bytes());
        assert_eq!(
            k(KeyCode::Char('c'), KeyModifiers::CONTROL).unwrap(),
            vec![3]
        );
        assert_eq!(
            k(KeyCode::Char(' '), KeyModifiers::CONTROL).unwrap(),
            vec![0]
        );
        assert_eq!(k(KeyCode::Char('x'), KeyModifiers::ALT).unwrap(), b"\x1bx");
        assert_eq!(
            k(
                KeyCode::Char('a'),
                KeyModifiers::ALT | KeyModifiers::CONTROL
            )
            .unwrap(),
            vec![0x1b, 1]
        );
        assert_eq!(k(KeyCode::Enter, N).unwrap(), b"\r");
        assert_eq!(k(KeyCode::Enter, KeyModifiers::SHIFT).unwrap(), b"\x1b\r");
        assert_eq!(k(KeyCode::Enter, KeyModifiers::ALT).unwrap(), b"\x1b\r");
        assert_eq!(k(KeyCode::Backspace, N).unwrap(), vec![0x7f]);
        assert_eq!(k(KeyCode::Tab, N).unwrap(), b"\t");
        assert_eq!(k(KeyCode::BackTab, KeyModifiers::SHIFT).unwrap(), b"\x1b[Z");
        assert_eq!(k(KeyCode::Esc, N).unwrap(), b"\x1b");
    }

    #[test]
    fn special_keys() {
        assert_eq!(k(KeyCode::Up, N).unwrap(), b"\x1b[A");
        assert_eq!(
            encode_key(&KeyEvent::new(KeyCode::Up, N), true).unwrap(),
            b"\x1bOA"
        );
        assert_eq!(
            k(KeyCode::Right, KeyModifiers::CONTROL).unwrap(),
            b"\x1b[1;5C"
        );
        assert_eq!(k(KeyCode::Home, N).unwrap(), b"\x1b[H");
        assert_eq!(k(KeyCode::End, N).unwrap(), b"\x1b[F");
        assert_eq!(k(KeyCode::PageUp, N).unwrap(), b"\x1b[5~");
        assert_eq!(
            k(KeyCode::Delete, KeyModifiers::SHIFT).unwrap(),
            b"\x1b[3;2~"
        );
        assert_eq!(k(KeyCode::F(1), N).unwrap(), b"\x1bOP");
        assert_eq!(k(KeyCode::F(5), N).unwrap(), b"\x1b[15~");
        assert_eq!(k(KeyCode::F(12), N).unwrap(), b"\x1b[24~");
    }

    #[test]
    fn paste() {
        assert_eq!(encode_paste("a\nb", false), b"a\rb");
        assert_eq!(encode_paste("x", true), b"\x1b[200~x\x1b[201~");
    }
}
