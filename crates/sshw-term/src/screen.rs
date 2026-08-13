//! The parsed terminal: a thin read facade over [`vt100`].
//!
//! `vt100::Screen` already answers most of what a pane needs to draw itself, so
//! this module adds only the two things it cannot:
//!
//! 1. **The window title.** `vt100` reports OSC 0/1/2 through the [`Callbacks`]
//!    trait and then forgets them — there is no `Screen::title()`. `sshw` uses
//!    the title the way Herdr does, as the pane label (Yazi sets it to the cwd,
//!    a shell to the running command), so [`TermCallbacks`] latches it.
//! 2. **Scrollback as a verb.** `Screen::set_scrollback` is an absolute offset;
//!    the UI wants "up a page", "back to the live view".
//!
//! Everything here is `&self` reads over an already-parsed grid, so it is cheap
//! to call from the render loop.

use unicode_width::UnicodeWidthStr as _;
use vt100::Callbacks;

/// Terminal events that affect the pane but not the grid.
///
/// `vt100` hands these to us as they are parsed and keeps no copy, so the last
/// value of each is latched here.
#[derive(Debug, Default, Clone)]
pub struct TermCallbacks {
    title: Option<String>,
    icon_name: Option<String>,
    bells: u64,
    resize_request: Option<(u16, u16)>,
}

impl Callbacks for TermCallbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(decode(title));
    }

    fn set_window_icon_name(&mut self, _: &mut vt100::Screen, icon_name: &[u8]) {
        self.icon_name = Some(decode(icon_name));
    }

    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        // Counted rather than acted upon: the pane list wants to show "this one
        // beeped since you last looked at it", which needs a value that only
        // the reader of the count can clear.
        self.bells = self.bells.saturating_add(1);
    }

    fn resize(&mut self, _: &mut vt100::Screen, request: (u16, u16)) {
        // A child asking to be resized (CSI 8 t) is only a request: pane
        // geometry belongs to the layout, so we record it and let the app
        // decide. Ignoring it silently would make debugging Yazi's occasional
        // resize chatter impossible.
        self.resize_request = Some(request);
    }
}

/// Terminal titles are byte strings from an untrusted child process; a mangled
/// UTF-8 sequence must not cost us the label.
fn decode(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A parsed terminal screen with its scrollback.
///
/// Wraps `vt100::Parser` so that the parser type parameter (needed for the
/// title callbacks) does not leak into every signature in the crate.
pub struct Term {
    parser: vt100::Parser<TermCallbacks>,
}

impl std::fmt::Debug for Term {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (rows, cols) = self.size();
        f.debug_struct("Term")
            .field("rows", &rows)
            .field("cols", &cols)
            .field("title", &self.title())
            .field("alternate_screen", &self.alternate_screen())
            .field("scrollback_offset", &self.scrollback_offset())
            .finish()
    }
}

impl Term {
    /// A terminal of `rows` x `cols` retaining `scrollback_len` lines of
    /// history.
    #[must_use]
    pub fn new(rows: u16, cols: u16, scrollback_len: usize) -> Self {
        Self {
            parser: vt100::Parser::new_with_callbacks(
                rows,
                cols,
                scrollback_len,
                TermCallbacks::default(),
            ),
        }
    }

    /// Feed bytes read from the child.
    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// The underlying screen, for anything this facade does not cover.
    #[must_use]
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// `(rows, cols)`.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        self.screen().size()
    }

    /// Resize the emulated screen.
    ///
    /// Only the parser side; [`crate::PtySession::resize`] is what keeps the
    /// pty in step, and callers should go through it so the child is told too.
    pub fn set_size(&mut self, rows: u16, cols: u16) {
        self.parser.screen_mut().set_size(rows, cols);
    }

    /// The cell at `(row, col)` of the *visible* screen, honouring the current
    /// scrollback offset.
    #[must_use]
    pub fn cell(&self, row: u16, col: u16) -> Option<&vt100::Cell> {
        self.screen().cell(row, col)
    }

    /// Cursor position as `(row, col)`.
    #[must_use]
    pub fn cursor(&self) -> (u16, u16) {
        self.screen().cursor_position()
    }

    /// Whether a cursor should be drawn at all.
    ///
    /// False while scrolled back, because the cursor belongs to the live view
    /// and painting it over history is a lie about where typing will land.
    #[must_use]
    pub fn cursor_visible(&self) -> bool {
        !self.screen().hide_cursor() && self.scrollback_offset() == 0
    }

    /// Whether the child is on the alternate screen — true for full-screen apps
    /// like Yazi, false for a plain shell.
    ///
    /// Panes use this to decide whether mouse wheel events mean "scroll our
    /// scrollback" (normal screen) or "forward to the child" (alternate).
    #[must_use]
    pub fn alternate_screen(&self) -> bool {
        self.screen().alternate_screen()
    }

    /// Whether the child asked for bracketed paste.
    #[must_use]
    pub fn bracketed_paste(&self) -> bool {
        self.screen().bracketed_paste()
    }

    /// Whether the child is in application-cursor-key mode, which changes the
    /// bytes arrow keys must be encoded as.
    #[must_use]
    pub fn application_cursor(&self) -> bool {
        self.screen().application_cursor()
    }

    /// The last window title set by the child (OSC 2), if any.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.parser.callbacks().title.as_deref()
    }

    /// The last icon name set by the child (OSC 1), if any.
    #[must_use]
    pub fn icon_name(&self) -> Option<&str> {
        self.parser.callbacks().icon_name.as_deref()
    }

    /// The pane label: the window title, falling back to the icon name.
    ///
    /// Trimmed, and empty titles are treated as absent — a child that clears
    /// its title with `\x1b]2;\x07` means "I have no label now", and showing an
    /// empty tab is worse than showing the fallback the caller has.
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        [self.title(), self.icon_name()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|label| !label.is_empty())
    }

    /// The label truncated to `max_cols` display columns, for a tab strip.
    ///
    /// Width-aware rather than byte- or char-aware, because a Yazi title is a
    /// path that may well contain CJK.
    #[must_use]
    pub fn label_truncated(&self, max_cols: usize) -> Option<String> {
        let label = self.label()?;
        if label.width() <= max_cols {
            return Some(label.to_owned());
        }
        // Reserve a column for the ellipsis; below that there is no room to say
        // anything at all.
        let budget = max_cols.checked_sub(1)?;
        let mut out = String::new();
        let mut used = 0;
        for c in label.chars() {
            let w = c.to_string().width();
            if used + w > budget {
                break;
            }
            used += w;
            out.push(c);
        }
        out.push('…');
        Some(out)
    }

    /// Number of bells received since the terminal was created.
    #[must_use]
    pub fn bell_count(&self) -> u64 {
        self.parser.callbacks().bells
    }

    /// The last resize the child asked for (CSI 8 t), if any.
    #[must_use]
    pub fn resize_request(&self) -> Option<(u16, u16)> {
        self.parser.callbacks().resize_request
    }

    /// Lines currently scrolled back; `0` is the live view.
    #[must_use]
    pub fn scrollback_offset(&self) -> usize {
        self.screen().scrollback()
    }

    /// Whether the view is showing history rather than the live screen.
    #[must_use]
    pub fn is_scrolled(&self) -> bool {
        self.scrollback_offset() > 0
    }

    /// Scroll `lines` back into history, returning the offset actually reached.
    ///
    /// `vt100` clamps to the retained history, so the return value is how the
    /// caller learns it has hit the top (the offset did not move).
    pub fn scroll_up(&mut self, lines: usize) -> usize {
        let target = self.scrollback_offset().saturating_add(lines);
        self.parser.screen_mut().set_scrollback(target);
        self.scrollback_offset()
    }

    /// Scroll `lines` forward towards the live view, returning the new offset.
    pub fn scroll_down(&mut self, lines: usize) -> usize {
        let target = self.scrollback_offset().saturating_sub(lines);
        self.parser.screen_mut().set_scrollback(target);
        self.scrollback_offset()
    }

    /// Jump back to the live view.
    pub fn scroll_to_bottom(&mut self) {
        self.parser.screen_mut().set_scrollback(0);
    }

    /// Plain-text contents of the visible screen, with trailing blanks removed.
    ///
    /// Primarily for tests and for "copy the pane" — it carries no formatting.
    #[must_use]
    pub fn contents(&self) -> String {
        self.screen().contents()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A terminal with the given text already parsed into it.
    fn term_with(bytes: &[u8]) -> Term {
        let mut term = Term::new(10, 20, 100);
        term.process(bytes);
        term
    }

    #[test]
    fn plain_text_lands_at_the_origin() {
        let term = term_with(b"hello");
        assert_eq!(term.contents(), "hello");
        assert_eq!(term.cursor(), (0, 5));
        assert_eq!(term.cell(0, 0).unwrap().contents(), "h");
        assert_eq!(term.cell(0, 4).unwrap().contents(), "o");
        assert!(!term.cell(0, 5).unwrap().has_contents());
    }

    #[test]
    fn erase_display_clears_the_grid_but_not_the_cursor() {
        let mut term = term_with(b"hello\r\nworld");
        assert_eq!(term.contents(), "hello\nworld");

        term.process(b"\x1b[2J");
        assert_eq!(term.contents(), "");
        // ED does not home the cursor; it stayed where "world" ended.
        assert_eq!(term.cursor(), (1, 5));
    }

    #[test]
    fn sgr_sets_colours_and_attributes() {
        let term = term_with(b"a\x1b[31mR\x1b[1;4;38;2;10;20;30mX\x1b[mz");

        let plain = term.cell(0, 0).unwrap();
        assert_eq!(plain.fgcolor(), vt100::Color::Default);
        assert!(!plain.bold());

        let red = term.cell(0, 1).unwrap();
        assert_eq!(red.contents(), "R");
        assert_eq!(red.fgcolor(), vt100::Color::Idx(1));

        let truecolor = term.cell(0, 2).unwrap();
        assert_eq!(truecolor.fgcolor(), vt100::Color::Rgb(10, 20, 30));
        assert!(truecolor.bold());
        assert!(truecolor.underline());

        let reset = term.cell(0, 3).unwrap();
        assert_eq!(reset.fgcolor(), vt100::Color::Default);
        assert!(!reset.bold());
    }

    #[test]
    fn cursor_addressing_is_one_based_on_the_wire() {
        let mut term = Term::new(10, 20, 0);
        term.process(b"\x1b[5;10H");
        // CSI row;col H is 1-based; our accessor is 0-based.
        assert_eq!(term.cursor(), (4, 9));

        term.process(b"X");
        assert_eq!(term.cell(4, 9).unwrap().contents(), "X");
        assert_eq!(term.cursor(), (4, 10));
    }

    #[test]
    fn cursor_visibility_follows_dectcem_and_scrollback() {
        let mut term = Term::new(4, 20, 100);
        assert!(term.cursor_visible());

        term.process(b"\x1b[?25l");
        assert!(!term.cursor_visible());
        term.process(b"\x1b[?25h");
        assert!(term.cursor_visible());

        // Scrolled back, the cursor is not where typing would go.
        term.process(b"a\r\nb\r\nc\r\nd\r\ne\r\nf");
        assert_eq!(term.scroll_up(2), 2);
        assert!(!term.cursor_visible());
        term.scroll_to_bottom();
        assert!(term.cursor_visible());
    }

    #[test]
    fn alternate_screen_flag_tracks_the_mode() {
        let mut term = Term::new(4, 10, 0);
        assert!(!term.alternate_screen());
        term.process(b"\x1b[?1049h");
        assert!(term.alternate_screen());
        term.process(b"\x1b[?1049l");
        assert!(!term.alternate_screen());
    }

    #[test]
    fn osc_titles_become_the_pane_label() {
        let mut term = Term::new(4, 10, 0);
        assert_eq!(term.label(), None);

        term.process(b"\x1b]1;icon\x07");
        assert_eq!(term.icon_name(), Some("icon"));
        assert_eq!(term.label(), Some("icon"));

        term.process(b"\x1b]2;~/repos/aria\x07");
        assert_eq!(term.title(), Some("~/repos/aria"));
        assert_eq!(term.label(), Some("~/repos/aria"));

        // Clearing the title falls back rather than showing an empty tab.
        term.process(b"\x1b]2;\x07");
        assert_eq!(term.title(), Some(""));
        assert_eq!(term.label(), Some("icon"));
    }

    #[test]
    fn label_truncation_counts_display_columns() {
        let mut term = Term::new(4, 10, 0);
        term.process("\x1b]2;世界世界\x07".as_bytes());
        // Four CJK chars are eight columns wide.
        assert_eq!(term.label_truncated(8).as_deref(), Some("世界世界"));
        // Five columns: ellipsis takes one, leaving room for two chars.
        assert_eq!(term.label_truncated(5).as_deref(), Some("世界…"));
        assert_eq!(term.label_truncated(0), None);
    }

    #[test]
    fn scrollback_moves_the_visible_window() {
        let mut term = Term::new(2, 10, 100);
        term.process(b"one\r\ntwo\r\nthree\r\nfour");
        assert_eq!(term.contents(), "three\nfour");

        assert_eq!(term.scroll_up(1), 1);
        assert_eq!(term.contents(), "two\nthree");
        assert_eq!(term.scroll_up(1), 2);
        assert_eq!(term.contents(), "one\ntwo");

        // Clamped at the top of the retained history.
        assert_eq!(term.scroll_up(1000), 2);
        assert!(term.is_scrolled());

        assert_eq!(term.scroll_down(1), 1);
        term.scroll_to_bottom();
        assert_eq!(term.scrollback_offset(), 0);
        assert_eq!(term.contents(), "three\nfour");
    }

    #[test]
    fn resize_propagates_to_the_parser() {
        let mut term = Term::new(10, 20, 0);
        assert_eq!(term.size(), (10, 20));
        term.set_size(24, 80);
        assert_eq!(term.size(), (24, 80));
        // The grid really is that wide now.
        term.process(b"\x1b[1;80Hx");
        assert_eq!(term.cell(0, 79).unwrap().contents(), "x");
    }

    #[test]
    fn bells_are_counted() {
        let mut term = Term::new(4, 10, 0);
        assert_eq!(term.bell_count(), 0);
        term.process(b"\x07\x07");
        assert_eq!(term.bell_count(), 2);
    }

    #[test]
    fn wide_characters_occupy_two_cells_in_the_grid() {
        let mut term = Term::new(4, 10, 0);
        term.process("あa".as_bytes());

        let wide = term.cell(0, 0).unwrap();
        assert_eq!(wide.contents(), "あ");
        assert!(wide.is_wide());

        let continuation = term.cell(0, 1).unwrap();
        assert!(continuation.is_wide_continuation());

        // The ASCII char after it starts in the third column.
        assert_eq!(term.cell(0, 2).unwrap().contents(), "a");
        assert_eq!(term.cursor(), (0, 3));
    }
}
