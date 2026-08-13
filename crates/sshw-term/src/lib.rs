//! Terminal emulation for `sshw` panes.
//!
//! Every visible thing in `sshw` is another program's terminal: Yazi running on
//! the remote host through `ssh`, a shell, a Fresh editor. This crate is the
//! layer that makes those programs displayable inside our own TUI — spawn on a
//! pty, parse the byte stream into a grid, draw the grid into a `ratatui`
//! buffer.
//!
//! The split is deliberate and only three deep:
//!
//! - [`pty`] owns the operating-system side: the child process, the pty pair,
//!   and the reader thread that pumps output into the parser.
//! - [`screen`] is a read facade over `vt100`, plus the window-title tracking
//!   that `vt100` only surfaces through callbacks. Pane labels come from here.
//! - [`widget`] is pure rendering: grid in, `ratatui` cells out. No I/O, so it
//!   is testable against a `TestBackend` without spawning anything.
//!
//! Nothing above this crate should need to depend on `vt100` or `portable-pty`
//! directly, so both are re-exported.

pub mod pty;
pub mod screen;
pub mod widget;

pub use portable_pty::{ExitStatus, PtySize};
pub use pty::{PtyCommand, PtySession, SharedTerm};
pub use screen::Term;
pub use widget::TerminalView;

/// Re-exported so callers can name [`vt100::Color`] and friends without taking
/// their own dependency on a crate whose version we pin.
pub use vt100;
