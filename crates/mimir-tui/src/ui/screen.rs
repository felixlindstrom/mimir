//! Render a `vt100::Screen` into a ratatui `Buffer`.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};

pub fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

pub fn cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default()
        .fg(color(cell.fgcolor()))
        .bg(color(cell.bgcolor()));
    let mut m = Modifier::empty();
    if cell.bold() {
        m |= Modifier::BOLD;
    }
    if cell.dim() {
        m |= Modifier::DIM;
    }
    if cell.italic() {
        m |= Modifier::ITALIC;
    }
    if cell.underline() {
        m |= Modifier::UNDERLINED;
    }
    if cell.inverse() {
        m |= Modifier::REVERSED;
    }
    style = style.add_modifier(m);
    style
}

/// Draw the visible screen into `area`. Cells outside the screen are cleared. Cells inside
/// `selection` (inclusive (row, col) bounds, in reading order) are drawn reversed.
pub fn render_screen(
    screen: &vt100::Screen,
    area: Rect,
    buf: &mut Buffer,
    selection: Option<((u16, u16), (u16, u16))>,
) {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    for y in 0..area.height {
        for x in 0..area.width {
            let pos = Position::new(area.x + x, area.y + y);
            let Some(out) = buf.cell_mut(pos) else {
                continue;
            };
            out.reset();
            if y >= rows || x >= cols {
                continue;
            }
            let Some(cell) = screen.cell(y, x) else {
                continue;
            };
            if cell.is_wide_continuation() {
                // The preceding wide glyph covers this cell (ratatui's diff skips it).
                continue;
            }
            if cell.has_contents() {
                out.set_symbol(cell.contents());
            } else {
                out.set_symbol(" ");
            }
            let mut style = cell_style(cell);
            if selection.is_some_and(|(a, b)| (y, x) >= a && (y, x) <= b) {
                style = style.add_modifier(Modifier::REVERSED);
                if cell.inverse() {
                    style = style.remove_modifier(Modifier::REVERSED);
                }
            }
            out.set_style(style);
            // A wide glyph in the last visible column would spill over; blank it.
            if cell.is_wide() && x + 1 >= area.width {
                out.set_symbol(" ");
            }
        }
    }
}

/// Cursor position in absolute terminal coordinates, if it should be shown.
pub fn cursor(screen: &vt100::Screen, area: Rect) -> Option<Position> {
    if screen.hide_cursor() || screen.scrollback() > 0 {
        return None;
    }
    let (row, col) = screen.cursor_position();
    (row < area.height && col < area.width).then(|| Position::new(area.x + col, area.y + row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    fn parser(rows: u16, cols: u16) -> vt100::Parser {
        vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            100,
        )
    }

    #[test]
    fn renders_text_colors_and_attrs() {
        let mut p = parser(3, 10);
        p.process(b"\x1b[1;31mred\x1b[0m \x1b[38;5;200mx\x1b[38;2;1;2;3my\x1b[7mz\x1b[0m");
        let area = Rect::new(2, 1, 10, 3);
        let mut buf = Buffer::empty(Rect::new(0, 0, 14, 5));
        render_screen(p.screen(), area, &mut buf, None);
        let c = &buf[(2, 1)];
        assert_eq!(c.symbol(), "r");
        assert_eq!(c.fg, Color::Indexed(1));
        assert!(c.modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(5, 1)].symbol(), " ");
        assert_eq!(buf[(6, 1)].fg, Color::Indexed(200));
        assert_eq!(buf[(7, 1)].fg, Color::Rgb(1, 2, 3));
        assert!(buf[(8, 1)].modifier.contains(Modifier::REVERSED));
        assert_eq!(cursor(p.screen(), area), Some(Position::new(2 + 7, 1)));
        p.process(b"\x1b[?25l");
        assert_eq!(cursor(p.screen(), area), None);
    }

    #[test]
    fn wide_chars() {
        let mut p = parser(1, 6);
        p.process("日本".as_bytes());
        let area = Rect::new(0, 0, 6, 1);
        let mut buf = Buffer::empty(area);
        render_screen(p.screen(), area, &mut buf, None);
        assert_eq!(buf[(0, 0)].symbol(), "日");
        assert_eq!(buf[(2, 0)].symbol(), "本");
    }
}
