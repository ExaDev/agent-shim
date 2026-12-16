//! Unix TTY detection, window sizing, raw-mode RAII guards, and terminal reset.

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::process::{Command, Stdio};

#[cfg(unix)]
use rustix::termios::{OptionalActions, Termios, isatty, tcgetattr, tcgetwinsize, tcsetattr};

/// ANSI escape sequence emitted by `supervise` on cleanup to restore mouse,
/// bracketed-paste, focus, Kitty keyboard protocol, SGR styles, and cursor
/// visibility.
pub const TERMINAL_RESET_SEQUENCE: &str =
    "\x1b[?25h\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1004l\x1b[<u\x1b[0m";

/// Terminal dimensions in rows and columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinSize {
    /// Character rows.
    pub rows: u16,
    /// Character columns.
    pub cols: u16,
}

/// Check whether `fd` refers to a terminal device.
#[cfg(unix)]
pub fn isatty_fd<F: AsFd>(fd: F) -> bool {
    isatty(fd)
}

/// Check whether standard input is attached to a TTY.
#[cfg(unix)]
pub fn isatty_stdin() -> bool {
    isatty(io::stdin())
}

/// Check whether standard output is attached to a TTY.
#[cfg(unix)]
pub fn isatty_stdout() -> bool {
    isatty(io::stdout())
}

/// Query current window rows/columns for `fd`.
#[cfg(unix)]
pub fn window_size<F: AsFd>(fd: F) -> Option<WinSize> {
    let ws = tcgetwinsize(fd).ok()?;
    if ws.ws_col == 0 || ws.ws_row == 0 {
        return None;
    }
    Some(WinSize {
        rows: ws.ws_row,
        cols: ws.ws_col,
    })
}

/// Query window size from stdout or stdin if either is a TTY.
#[cfg(unix)]
pub fn current_window_size() -> Option<WinSize> {
    window_size(io::stdout()).or_else(|| window_size(io::stdin()))
}

/// RAII guard that puts a terminal FD into raw mode and restores original
/// termios attributes when dropped (or via [`Self::restore`]).
#[cfg(unix)]
pub struct RawModeGuard {
    fd: OwnedFd,
    original: Termios,
    restored: bool,
}

#[cfg(unix)]
impl RawModeGuard {
    /// Enter raw mode on `fd` (duplicating the descriptor safely via `dup`).
    pub fn enter(fd: BorrowedFd<'_>) -> io::Result<Self> {
        let dup_fd = rustix::io::dup(fd).map_err(io::Error::from)?;
        let original = tcgetattr(&dup_fd).map_err(io::Error::from)?;
        let mut raw = original.clone();
        raw.make_raw();
        tcsetattr(&dup_fd, OptionalActions::Now, &raw).map_err(io::Error::from)?;
        Ok(Self {
            fd: dup_fd,
            original,
            restored: false,
        })
    }

    /// Enter raw mode on standard input.
    pub fn enter_stdin() -> io::Result<Self> {
        Self::enter(io::stdin().as_fd())
    }

    /// Restore the saved terminal attributes immediately and consume the guard.
    pub fn restore(mut self) -> io::Result<()> {
        self.restored = true;
        tcsetattr(&self.fd, OptionalActions::Now, &self.original).map_err(io::Error::from)
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if !self.restored {
            let _ = tcsetattr(&self.fd, OptionalActions::Now, &self.original);
        }
    }
}

/// Write [`TERMINAL_RESET_SEQUENCE`] to `out` and flush.
pub fn reset_terminal_to<W: std::io::Write>(out: &mut W) -> std::io::Result<()> {
    out.write_all(TERMINAL_RESET_SEQUENCE.as_bytes())?;
    out.flush()
}

/// Write [`TERMINAL_RESET_SEQUENCE`] to stdout and run `stty sane` on stdio.
/// Best-effort: safe to call unconditionally during signal/shutdown cleanup.
#[cfg(unix)]
pub fn reset_terminal() {
    let mut stdout = io::stdout();
    let _ = reset_terminal_to(&mut stdout);
    if isatty_stdin() {
        let _ = Command::new("stty")
            .arg("sane")
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_sequence_matches_ts_constant() {
        assert_eq!(
            TERMINAL_RESET_SEQUENCE,
            "\x1b[?25h\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1004l\x1b[<u\x1b[0m"
        );
        let mut buf = Vec::new();
        reset_terminal_to(&mut buf).expect("write sequence");
        assert_eq!(buf, TERMINAL_RESET_SEQUENCE.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn tty_helpers_fail_gracefully_on_pipe() {
        let (r, _w) = crate::ipc::unix_socketpair().expect("socketpair");
        assert!(!isatty_fd(&r));
        assert_eq!(window_size(&r), None);
        assert!(RawModeGuard::enter(r.as_fd()).is_err());
    }
}
