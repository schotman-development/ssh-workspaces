//! Drawing a [`Term`] into a `ratatui` buffer.
//!
//! This is the only place that knows how a vt100 cell becomes a ratatui cell,
//! and it is pure: no locks, no I/O, no interior mutability. That is what lets
//! the rendering rules below be tested against a `TestBackend` rather than by
//! looking at a screenshot.
//!
//! Two rules are worth stating up front, because getting them wrong is what
//! makes an embedded terminal look broken:
//!
//! - **Wide characters own two columns.** The grid stores a CJK glyph in one
//!   cell and marks the next as a continuation. Drawing both would print the
//!   glyph twice and shift the rest of the line; the continuation column is
//!   skipped and blanked, which is also what `ratatui` itself does for wide
//!   graphemes.
//! - **Only the focused pane shows a cursor.** A workspace full of blinking
//!   cursors gives no clue where typing goes.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr as _;

use crate::screen::Term;

/// A widget rendering a terminal screen.
///
/// Cheap to construct and `Copy`, so a pane can build one per frame.
#[derive(Debug, Clone, Copy)]
pub struct TerminalView<'a> {
    term: &'a Term,
    focused: bool,
}

impl<'a> TerminalView<'a> {
    /// View of `term`, unfocused.
    #[must_use]
    pub fn new(term: &'a Term) -> Self {
        Self {
            term,
            focused: false,
        }
    }

    /// Whether this pane has keyboard focus, which is what decides if the
    /// cursor is drawn.
    #[must_use]
    pub fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    /// Where the real terminal cursor should be put for this pane, in absolute
    /// buffer coordinates.
    ///
    /// [`render`](Widget::render) already draws a block cursor by inverting the
    /// cell, which is enough on its own. Callers that would rather have the
    /// host terminal's own cursor (so it blinks, and so screen readers and
    /// IMEs can find it) pass this to `Frame::set_cursor_position` as well.
    #[must_use]
    pub fn cursor_position(&self, area: Rect) -> Option<Position> {
        if !self.focused || !self.term.cursor_visible() {
            return None;
        }
        let (row, col) = self.term.cursor();
        // Out-of-area cursors are dropped rather than clamped: a clamped cursor
        // would sit on a cell that is not where typing goes.
        if row >= area.height || col >= area.width {
            return None;
        }
        Some(Position::new(area.x + col, area.y + row))
    }
}

impl Widget for TerminalView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }

        let (rows, cols) = self.term.size();
        // Clip rather than assume: a pane's area is decided by the layout and
        // is only resized to match the pty on the next tick, so for one frame
        // after a window resize the two disagree.
        let draw_rows = area.height.min(rows);
        let draw_cols = area.width.min(cols);

        self.blank_surplus(area, draw_rows, draw_cols, buf);

        for row in 0..draw_rows {
            let mut col = 0;
            while col < draw_cols {
                col += self.draw_cell(area, row, col, draw_cols, buf);
            }
        }

        self.draw_cursor(area, draw_rows, draw_cols, buf);
    }
}

impl Widget for &TerminalView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        (*self).render(area, buf);
    }
}

impl TerminalView<'_> {
    /// Clear the part of `area` the terminal does not cover.
    ///
    /// Without this, a pane larger than its terminal shows whatever the
    /// previous frame left in those cells — usually the borders of the widget
    /// that used to live there.
    fn blank_surplus(&self, area: Rect, draw_rows: u16, draw_cols: u16, buf: &mut Buffer) {
        if draw_rows >= area.height && draw_cols >= area.width {
            return;
        }
        for y in 0..area.height {
            for x in 0..area.width {
                if y < draw_rows && x < draw_cols {
                    continue;
                }
                if let Some(cell) = buf.cell_mut((area.x + x, area.y + y)) {
                    cell.reset();
                }
            }
        }
    }

    /// Draw the cell at grid position `(row, col)`, returning how many columns
    /// it consumed (always at least 1, so the caller cannot loop forever).
    fn draw_cell(&self, area: Rect, row: u16, col: u16, draw_cols: u16, buf: &mut Buffer) -> u16 {
        let Some(cell) = self.term.cell(row, col) else {
            return 1;
        };
        // The right-hand half of a wide character: already painted with its
        // left half, and painting it again would duplicate the glyph.
        if cell.is_wide_continuation() {
            return 1;
        }

        let style = cell_style(cell);
        let contents = cell.contents();
        // `unicode-width` is the authority on how many columns the glyph will
        // actually take in the host terminal — vt100's own `is_wide` flag is
        // derived from the same table, but the cell may also carry combining
        // marks, and the width of the whole cluster is what matters.
        let width = if contents.is_empty() {
            1
        } else {
            u16::try_from(contents.width()).unwrap_or(1).max(1)
        };

        // A wide glyph whose second column falls outside the pane would bleed
        // into the neighbouring pane, so it degrades to a blank.
        let fits = col + width <= draw_cols;

        if let Some(target) = buf.cell_mut((area.x + col, area.y + row)) {
            if contents.is_empty() || !fits {
                target.set_symbol(" ");
            } else {
                target.set_symbol(contents);
            }
            target.set_style(style);
        }

        // ratatui's convention for a multi-column grapheme: the covered cells
        // carry no symbol of their own. They keep the style so the background
        // stays continuous under the glyph.
        for extra in 1..width {
            if let Some(target) = buf.cell_mut((area.x + col + extra, area.y + row)) {
                target.reset();
                target.set_style(style);
            }
        }

        width
    }

    fn draw_cursor(&self, area: Rect, draw_rows: u16, draw_cols: u16, buf: &mut Buffer) {
        if !self.focused || !self.term.cursor_visible() {
            return;
        }
        let (row, col) = self.term.cursor();
        if row >= draw_rows || col >= draw_cols {
            return;
        }
        if let Some(target) = buf.cell_mut((area.x + col, area.y + row)) {
            // Toggle rather than set, so the cursor stays visible on text that
            // is already reverse-video (a selected entry in Yazi, for example).
            target.modifier.toggle(Modifier::REVERSED);
        }
    }
}

/// Translate a vt100 cell's attributes into a ratatui style.
fn cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::default()
        .fg(convert_color(cell.fgcolor()))
        .bg(convert_color(cell.bgcolor()));

    let mut modifier = Modifier::empty();
    modifier.set(Modifier::BOLD, cell.bold());
    modifier.set(Modifier::DIM, cell.dim());
    modifier.set(Modifier::ITALIC, cell.italic());
    modifier.set(Modifier::UNDERLINED, cell.underline());
    modifier.set(Modifier::REVERSED, cell.inverse());
    if !modifier.is_empty() {
        style = style.add_modifier(modifier);
    }
    style
}

/// vt100 colour to ratatui colour.
///
/// The first sixteen palette entries become ratatui's named colours rather than
/// `Indexed`, because backends emit the short SGR codes for those, which is
/// what terminals with a remapped palette expect.
fn convert_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => indexed_color(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn indexed_color(index: u8) -> Color {
    match index {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        7 => Color::Gray,
        8 => Color::DarkGray,
        9 => Color::LightRed,
        10 => Color::LightGreen,
        11 => Color::LightYellow,
        12 => Color::LightBlue,
        13 => Color::LightMagenta,
        14 => Color::LightCyan,
        15 => Color::White,
        other => Color::Indexed(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term_with(rows: u16, cols: u16, bytes: &[u8]) -> Term {
        let mut term = Term::new(rows, cols, 100);
        term.process(bytes);
        term
    }

    /// Render into a buffer of exactly `area`, starting from a dirty buffer so
    /// that "did it clear what it should?" is testable.
    fn render(view: TerminalView<'_>, area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        for cell in buf.content.iter_mut() {
            cell.set_symbol("#");
        }
        view.render(area, &mut buf);
        buf
    }

    fn line(buf: &Buffer, y: u16) -> String {
        (buf.area.left()..buf.area.right())
            .map(|x| buf[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn text_and_blanks_are_drawn() {
        let term = term_with(3, 8, b"hi\r\nthere");
        let buf = render(TerminalView::new(&term), Rect::new(0, 0, 8, 3));

        assert_eq!(line(&buf, 0), "hi      ");
        assert_eq!(line(&buf, 1), "there   ");
        assert_eq!(line(&buf, 2), "        ");
    }

    #[test]
    fn colours_and_attributes_reach_the_buffer() {
        let term = term_with(
            1,
            10,
            b"\x1b[31;44mR\x1b[m\x1b[1mB\x1b[m\x1b[3mI\x1b[m\x1b[4mU\x1b[m\x1b[2mD\x1b[m\x1b[7mV\x1b[m",
        );
        let buf = render(TerminalView::new(&term), Rect::new(0, 0, 10, 1));

        let red = &buf[(0, 0)];
        assert_eq!(red.symbol(), "R");
        assert_eq!(red.fg, Color::Red);
        assert_eq!(red.bg, Color::Blue);

        assert!(buf[(1, 0)].modifier.contains(Modifier::BOLD));
        assert!(buf[(2, 0)].modifier.contains(Modifier::ITALIC));
        assert!(buf[(3, 0)].modifier.contains(Modifier::UNDERLINED));
        assert!(buf[(4, 0)].modifier.contains(Modifier::DIM));
        assert!(buf[(5, 0)].modifier.contains(Modifier::REVERSED));

        // Attributes end where the reset says they do.
        assert_eq!(buf[(6, 0)].fg, Color::Reset);
        assert!(buf[(6, 0)].modifier.is_empty());
    }

    #[test]
    fn indexed_and_true_colour_are_distinguished() {
        let term = term_with(1, 6, b"\x1b[38;5;9mA\x1b[38;5;200mB\x1b[38;2;1;2;3mC");
        let buf = render(TerminalView::new(&term), Rect::new(0, 0, 6, 1));

        // 0-15 map to the named colours...
        assert_eq!(buf[(0, 0)].fg, Color::LightRed);
        // ...everything above stays indexed...
        assert_eq!(buf[(1, 0)].fg, Color::Indexed(200));
        // ...and 24-bit colour survives intact.
        assert_eq!(buf[(2, 0)].fg, Color::Rgb(1, 2, 3));
    }

    #[test]
    fn wide_characters_take_two_columns_and_are_drawn_once() {
        let term = term_with(1, 10, "あx".as_bytes());
        let buf = render(TerminalView::new(&term), Rect::new(0, 0, 10, 1));

        assert_eq!(buf[(0, 0)].symbol(), "あ");
        // The continuation column carries no symbol of its own — the glyph is
        // not repeated, and the column is not left with stale content.
        assert_eq!(buf[(1, 0)].symbol(), " ");
        // The next character keeps its grid column.
        assert_eq!(buf[(2, 0)].symbol(), "x");
        // One glyph, one blank continuation, then the rest of the row.
        assert_eq!(line(&buf, 0), format!("あ x{}", " ".repeat(7)));
    }

    #[test]
    fn a_wide_character_straddling_the_clip_becomes_a_blank() {
        // The glyph sits in the last visible column; its right half would land
        // in the pane next door.
        let term = term_with(1, 10, "xあ".as_bytes());
        let buf = render(TerminalView::new(&term), Rect::new(0, 0, 2, 1));

        assert_eq!(buf[(0, 0)].symbol(), "x");
        assert_eq!(buf[(1, 0)].symbol(), " ");
    }

    #[test]
    fn rendering_into_a_smaller_area_clips_instead_of_panicking() {
        let term = term_with(24, 80, b"\x1b[10;40Hdeep\x1b[1;1Hedge");
        let buf = render(TerminalView::new(&term), Rect::new(0, 0, 4, 2));

        assert_eq!(line(&buf, 0), "edge");
        assert_eq!(line(&buf, 1), "    ");
        assert_eq!(buf.area, Rect::new(0, 0, 4, 2));
    }

    #[test]
    fn an_area_larger_than_the_terminal_is_blanked() {
        let term = term_with(1, 3, b"ab");
        let buf = render(TerminalView::new(&term), Rect::new(0, 0, 6, 2));

        assert_eq!(line(&buf, 0), "ab    ");
        // The dirty '#' fill is gone from the rows the terminal does not cover.
        assert_eq!(line(&buf, 1), "      ");
    }

    #[test]
    fn rendering_at_an_offset_respects_the_area_origin() {
        let term = term_with(2, 4, b"ab\r\ncd");
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 4));
        TerminalView::new(&term).render(Rect::new(3, 1, 4, 2), &mut buf);

        assert_eq!(buf[(3, 1)].symbol(), "a");
        assert_eq!(buf[(4, 1)].symbol(), "b");
        assert_eq!(buf[(3, 2)].symbol(), "c");
        // Outside the area, untouched.
        assert_eq!(buf[(0, 0)].symbol(), " ");
    }

    #[test]
    fn the_cursor_is_drawn_only_when_focused() {
        let term = term_with(2, 4, b"ab");

        let unfocused = render(TerminalView::new(&term), Rect::new(0, 0, 4, 2));
        assert!(!unfocused[(2, 0)].modifier.contains(Modifier::REVERSED));

        let focused = render(
            TerminalView::new(&term).focused(true),
            Rect::new(0, 0, 4, 2),
        );
        assert!(focused[(2, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn the_cursor_inverts_rather_than_sets_reverse_video() {
        // Cursor sitting on already-inverse text must still be visible, which
        // means it has to *toggle* the attribute.
        let term = term_with(1, 4, b"\x1b[7mab\x1b[1;1H");
        let buf = render(
            TerminalView::new(&term).focused(true),
            Rect::new(0, 0, 4, 1),
        );
        assert!(!buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(1, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn a_hidden_cursor_is_not_drawn() {
        let term = term_with(1, 4, b"ab\x1b[?25l");
        let buf = render(
            TerminalView::new(&term).focused(true),
            Rect::new(0, 0, 4, 1),
        );
        assert!(!buf[(2, 0)].modifier.contains(Modifier::REVERSED));
        assert_eq!(
            TerminalView::new(&term)
                .focused(true)
                .cursor_position(Rect::new(0, 0, 4, 1)),
            None
        );
    }

    #[test]
    fn cursor_position_is_reported_in_buffer_coordinates() {
        let mut term = Term::new(10, 20, 0);
        term.process(b"\x1b[5;10H");

        let view = TerminalView::new(&term).focused(true);
        assert_eq!(
            view.cursor_position(Rect::new(2, 3, 20, 10)),
            Some(Position::new(2 + 9, 3 + 4))
        );
        // Unfocused panes have no cursor to place.
        assert_eq!(
            TerminalView::new(&term).cursor_position(Rect::new(2, 3, 20, 10)),
            None
        );
        // Nor does one clipped out of view.
        assert_eq!(view.cursor_position(Rect::new(0, 0, 4, 2)), None);
    }

    #[test]
    fn scrolled_back_panes_render_history_without_a_cursor() {
        let mut term = Term::new(2, 6, 100);
        term.process(b"one\r\ntwo\r\nthree\r\nfour");
        term.scroll_up(2);

        let buf = render(
            TerminalView::new(&term).focused(true),
            Rect::new(0, 0, 6, 2),
        );
        assert_eq!(line(&buf, 0), "one   ");
        assert_eq!(line(&buf, 1), "two   ");
        assert!(
            buf.content
                .iter()
                .all(|c| !c.modifier.contains(Modifier::REVERSED)),
            "no cursor should be painted over scrollback"
        );
    }

    #[test]
    fn a_zero_sized_area_renders_nothing() {
        let term = term_with(4, 4, b"xxxx");
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 4));
        // Must not panic, and must not touch the buffer.
        TerminalView::new(&term).render(Rect::new(0, 0, 0, 0), &mut buf);
        assert_eq!(buf[(0, 0)].symbol(), " ");
    }
}
