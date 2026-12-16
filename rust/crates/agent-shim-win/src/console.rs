//! Windows Console API wrappers: TTY detection, window dimensions, VT output
//! enabling, and raw-mode RAII guards.

/// ANSI escape sequence emitted by `supervise` on cleanup to restore mouse,
/// bracketed-paste, focus, Kitty keyboard protocol, SGR styles, and cursor
/// visibility.
pub const TERMINAL_RESET_SEQUENCE: &str =
    "\x1b[?25h\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[?1004l\x1b[<u\x1b[0m";

/// Win32 `ENABLE_PROCESSED_INPUT` flag bit.
const BIT_ENABLE_PROCESSED_INPUT: u32 = 0x0001;
/// Win32 `ENABLE_LINE_INPUT` flag bit.
const BIT_ENABLE_LINE_INPUT: u32 = 0x0002;
/// Win32 `ENABLE_ECHO_INPUT` flag bit.
const BIT_ENABLE_ECHO_INPUT: u32 = 0x0004;
/// Win32 `ENABLE_VIRTUAL_TERMINAL_INPUT` flag bit.
const BIT_ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;
/// Win32 `ENABLE_VIRTUAL_TERMINAL_PROCESSING` flag bit (console output).
const BIT_ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

/// Console window dimensions in rows and columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleSize {
    /// Visible character rows.
    pub rows: u16,
    /// Visible character columns.
    pub cols: u16,
}

/// Compute visible console window dimensions from a Win32 `SMALL_RECT`.
pub fn console_size_from_window(
    left: i16,
    top: i16,
    right: i16,
    bottom: i16,
) -> Option<ConsoleSize> {
    let cols = i32::from(right) - i32::from(left) + 1;
    let rows = i32::from(bottom) - i32::from(top) + 1;
    if cols <= 0 || rows <= 0 {
        return None;
    }
    Some(ConsoleSize {
        rows: u16::try_from(rows).ok()?,
        cols: u16::try_from(cols).ok()?,
    })
}

/// Compute Win32 console input mode bits for raw interactive prompt reading:
/// disables echo, line buffering, and Ctrl-C signal translation while enabling
/// virtual-terminal key escape sequences.
pub fn raw_input_mode_bits(current: u32) -> u32 {
    (current & !(BIT_ENABLE_ECHO_INPUT | BIT_ENABLE_LINE_INPUT | BIT_ENABLE_PROCESSED_INPUT))
        | BIT_ENABLE_VIRTUAL_TERMINAL_INPUT
}

/// Compute Win32 console output mode bits with ANSI virtual-terminal sequence
/// processing enabled.
pub fn vt_output_mode_bits(current: u32) -> u32 {
    current | BIT_ENABLE_VIRTUAL_TERMINAL_PROCESSING
}

#[cfg(windows)]
mod imp {
    use std::io;

    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, GetConsoleMode, GetConsoleScreenBufferInfo,
        GetStdHandle, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
    };

    use super::{ConsoleSize, console_size_from_window, raw_input_mode_bits, vt_output_mode_bits};

    fn std_console_handle(which: STD_HANDLE) -> Option<HANDLE> {
        // SAFETY: `GetStdHandle` is a standard Win32 thread-safe handle lookup.
        let handle = unsafe { GetStdHandle(which) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(handle)
        }
    }

    fn console_mode(handle: HANDLE) -> io::Result<CONSOLE_MODE> {
        let mut mode: CONSOLE_MODE = 0;
        // SAFETY: `handle` is valid and non-null, and `mode` points to stack storage.
        let ok = unsafe { GetConsoleMode(handle, &mut mode) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(mode)
    }

    fn is_console_handle(which: STD_HANDLE) -> bool {
        let Some(handle) = std_console_handle(which) else {
            return false;
        };
        console_mode(handle).is_ok()
    }

    /// Return `true` if Windows standard input refers to a console screen buffer.
    pub fn is_console_stdin() -> bool {
        is_console_handle(STD_INPUT_HANDLE)
    }

    /// Return `true` if Windows standard output refers to a console screen buffer.
    pub fn is_console_stdout() -> bool {
        is_console_handle(STD_OUTPUT_HANDLE)
    }

    /// Query visible console dimensions from standard output.
    pub fn console_window_size() -> Option<ConsoleSize> {
        let handle = std_console_handle(STD_OUTPUT_HANDLE)?;
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: `handle` is a valid stdout handle and `info` is stack-allocated.
        let ok = unsafe { GetConsoleScreenBufferInfo(handle, &mut info) };
        if ok == 0 {
            return None;
        }
        console_size_from_window(
            info.srWindow.Left,
            info.srWindow.Top,
            info.srWindow.Right,
            info.srWindow.Bottom,
        )
    }

    /// Enable ANSI/VT escape processing on Windows standard output when attached
    /// to a console.
    pub fn enable_vt_output() -> io::Result<()> {
        let Some(handle) = std_console_handle(STD_OUTPUT_HANDLE) else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "stdout is not attached",
            ));
        };
        let current = console_mode(handle)?;
        let desired = vt_output_mode_bits(current);
        if desired == current {
            return Ok(());
        }
        // SAFETY: `handle` is a verified console output handle.
        let ok = unsafe { SetConsoleMode(handle, desired) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// RAII guard that puts Windows console stdin into raw VT mode and restores
    /// the prior console mode on [`Self::restore`] or drop.
    pub struct ConsoleRawModeGuard {
        handle: HANDLE,
        original_mode: CONSOLE_MODE,
        restored: bool,
    }

    impl ConsoleRawModeGuard {
        /// Enter raw VT input mode on Windows standard input.
        pub fn enter_stdin() -> io::Result<Self> {
            let handle = std_console_handle(STD_INPUT_HANDLE).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "stdin is not a console")
            })?;
            let original_mode = console_mode(handle)?;
            let raw_mode = raw_input_mode_bits(original_mode);
            // SAFETY: `handle` is a verified stdin console handle.
            let ok = unsafe { SetConsoleMode(handle, raw_mode) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let _ = enable_vt_output();
            Ok(Self {
                handle,
                original_mode,
                restored: false,
            })
        }

        /// Restore the saved console input mode immediately.
        pub fn restore(mut self) -> io::Result<()> {
            self.restored = true;
            // SAFETY: `self.handle` is the stdin console handle obtained in `enter_stdin`.
            let ok = unsafe { SetConsoleMode(self.handle, self.original_mode) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for ConsoleRawModeGuard {
        fn drop(&mut self) {
            if !self.restored {
                // SAFETY: Best-effort restoration of the original stdin console mode.
                let _ = unsafe { SetConsoleMode(self.handle, self.original_mode) };
            }
        }
    }
}

#[cfg(windows)]
pub use imp::{
    ConsoleRawModeGuard, console_window_size, enable_vt_output, is_console_stdin, is_console_stdout,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_size_calculation_handles_valid_and_degenerate_rects() {
        assert_eq!(
            console_size_from_window(0, 0, 79, 23),
            Some(ConsoleSize { rows: 24, cols: 80 })
        );
        assert_eq!(
            console_size_from_window(5, 10, 84, 39),
            Some(ConsoleSize { rows: 30, cols: 80 })
        );
        assert_eq!(console_size_from_window(10, 0, 5, 10), None);
        assert_eq!(console_size_from_window(0, 10, 10, 5), None);
    }

    #[test]
    fn console_mode_helpers_set_raw_and_vt_bits() {
        let initial =
            BIT_ENABLE_ECHO_INPUT | BIT_ENABLE_LINE_INPUT | BIT_ENABLE_PROCESSED_INPUT | 0x0040;
        let raw = raw_input_mode_bits(initial);
        assert_eq!(raw & BIT_ENABLE_ECHO_INPUT, 0);
        assert_eq!(raw & BIT_ENABLE_LINE_INPUT, 0);
        assert_eq!(raw & BIT_ENABLE_PROCESSED_INPUT, 0);
        assert_ne!(raw & BIT_ENABLE_VIRTUAL_TERMINAL_INPUT, 0);
        assert_ne!(raw & 0x0040, 0);

        let vt = vt_output_mode_bits(0x0001);
        assert_eq!(vt, 0x0001 | BIT_ENABLE_VIRTUAL_TERMINAL_PROCESSING);
    }
}
