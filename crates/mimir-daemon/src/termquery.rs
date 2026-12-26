//! Answers terminal queries (CPR, DA, DECRQM, ...) that programs in a pane send to us.
//! Only the daemon answers; clients must not, or the program would get double replies.

#[derive(Default)]
pub struct QueryReplies {
    out: Vec<u8>,
}

impl QueryReplies {
    /// Take the replies queued so far.
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }
}

impl vt100::Callbacks for QueryReplies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let p0 = params.first().and_then(|p| p.first()).copied();
        match (i1, i2, c) {
            // Cursor position report.
            (None, None, 'n') if p0 == Some(6) => {
                let (row, col) = screen.cursor_position();
                self.out
                    .extend(format!("\x1b[{};{}R", row + 1, col + 1).bytes());
            }
            // Device status: OK.
            (None, None, 'n') if p0 == Some(5) => self.out.extend(b"\x1b[0n"),
            // DA1: VT220 class with ANSI color.
            (None, None, 'c') if matches!(p0, None | Some(0)) => self.out.extend(b"\x1b[?62;22c"),
            // DA2.
            (Some(b'>'), None, 'c') if matches!(p0, None | Some(0)) => {
                self.out.extend(b"\x1b[>0;0;0c")
            }
            // DECRQM: synchronized output is supported (and currently reset); others unknown.
            (Some(b'?'), Some(b'$'), 'p') => {
                if let Some(mode) = p0 {
                    let state = if mode == 2026 { 2 } else { 0 };
                    self.out.extend(format!("\x1b[?{mode};{state}$y").bytes());
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    fn replies(input: &str) -> Vec<u8> {
        let mut p = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            0,
            QueryReplies::default(),
        );
        p.process(input.as_bytes());
        p.callbacks_mut().take()
    }

    #[test]
    fn cursor_position() {
        assert_eq!(replies("\x1b[3;5H\x1b[6n"), b"\x1b[3;5R");
    }

    #[test]
    fn status_and_attributes() {
        assert_eq!(replies("\x1b[5n"), b"\x1b[0n");
        assert_eq!(replies("\x1b[c"), b"\x1b[?62;22c");
        assert_eq!(replies("\x1b[0c"), b"\x1b[?62;22c");
        assert_eq!(replies("\x1b[>c"), b"\x1b[>0;0;0c");
        assert_eq!(replies("\x1b[>0c"), b"\x1b[>0;0;0c");
    }

    #[test]
    fn decrqm() {
        assert_eq!(replies("\x1b[?2026$p"), b"\x1b[?2026;2$y");
        assert_eq!(replies("\x1b[?1234$p"), b"\x1b[?1234;0$y");
    }

    #[test]
    fn no_reply() {
        assert!(replies("hello\r\n\x1b[31mred\x1b[0m").is_empty());
        assert!(replies("\x1b[?u").is_empty());
    }
}
