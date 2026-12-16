//! Raw-TTY interactive prompt engine replacing `@clack/prompts`.
//!
//! Decodes raw CSI/SS3/UTF-8 terminal sequences, drives pure prompt state
//! machines (`select`, `multiselect`, `text`, `confirm`), and exposes a testable
//! [`PromptsPort`] abstraction + [`ScriptedPrompts`] test double.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};

/// Prompt outcome distinguishing a confirmed value from user cancellation
/// (Ctrl-C, Ctrl-D on empty prompt, or Esc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptOutcome<T> {
    /// Confirmed answer value.
    Value(T),
    /// User cancelled the prompt.
    Cancelled,
}

impl<T> PromptOutcome<T> {
    /// Return `true` if the user cancelled.
    pub fn is_cancel(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// Convert to `Some(value)` on confirmation, `None` on cancellation.
    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Value(v) => Some(v),
            Self::Cancelled => None,
        }
    }
}

/// Single option in [`SelectParams`] or [`MultiselectParams`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptOption {
    /// Machine value returned when chosen.
    pub value: String,
    /// Display label printed in the option list.
    pub label: String,
    /// Optional muted hint rendered beside the label.
    pub hint: Option<String>,
    /// Visible but non-selectable / non-toggleable option.
    pub disabled: bool,
}

impl PromptOption {
    /// Convenience constructor for a selectable option without a hint.
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            hint: None,
            disabled: false,
        }
    }
}

/// Parameters for [`PromptsPort::select`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectParams {
    /// Question prompt message.
    pub message: String,
    /// Available choices.
    pub options: Vec<PromptOption>,
    /// Optional starting cursor value.
    pub initial_value: Option<String>,
}

/// Parameters for [`PromptsPort::multiselect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiselectParams {
    /// Question prompt message.
    pub message: String,
    /// Available choices.
    pub options: Vec<PromptOption>,
    /// Values initially marked selected.
    pub initial_values: Vec<String>,
}

/// Validation callback returning `Some(error_message)` to reject input and re-prompt.
pub type ValidateFn<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Parameters for [`PromptsPort::text`].
pub struct TextParams<'a> {
    /// Question prompt message.
    pub message: String,
    /// Optional placeholder hint shown when empty.
    pub placeholder: Option<String>,
    /// Optional pre-filled text buffer.
    pub initial_value: Option<String>,
    /// Optional validator rejecting invalid answers inline.
    pub validate: Option<ValidateFn<'a>>,
}

/// Parameters for [`PromptsPort::confirm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmParams {
    /// Yes/no question prompt message.
    pub message: String,
    /// Initial selection (`true` = Yes, `false` = No).
    pub initial_value: bool,
}

/// Injectable interactive prompt port mirroring `src/configure.ts`'s `PromptsPort`.
pub trait PromptsPort {
    /// Print an intro banner line.
    fn intro(&self, message: &str);
    /// Print an outro banner line.
    fn outro(&self, message: &str);
    /// Print a cancellation notice.
    fn cancel(&self, message: &str);
    /// Ask the user to pick one option.
    fn select(&self, params: &SelectParams) -> io::Result<PromptOutcome<String>>;
    /// Ask the user to toggle zero or more options.
    fn multiselect(&self, params: &MultiselectParams) -> io::Result<PromptOutcome<Vec<String>>>;
    /// Ask the user for free-form text with optional validation.
    fn text(&self, params: &TextParams<'_>) -> io::Result<PromptOutcome<String>>;
    /// Ask a boolean yes/no confirmation question.
    fn confirm(&self, params: &ConfirmParams) -> io::Result<PromptOutcome<bool>>;
}

/// Normalized keyboard event decoded from raw terminal byte streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Enter,
    Space,
    Backspace,
    Delete,
    Tab,
    BackTab,
    Escape,
    CtrlC,
    CtrlD,
    Char(char),
}

/// Decode one leading key event from `bytes`, returning `(event, bytes_consumed)`.
pub fn decode_key_bytes(bytes: &[u8]) -> (Option<KeyEvent>, usize) {
    if bytes.is_empty() {
        return (None, 0);
    }
    match bytes[0] {
        0x03 => (Some(KeyEvent::CtrlC), 1),
        0x04 => (Some(KeyEvent::CtrlD), 1),
        b'\r' | b'\n' => (Some(KeyEvent::Enter), 1),
        0x7f | 0x08 => (Some(KeyEvent::Backspace), 1),
        b'\t' => (Some(KeyEvent::Tab), 1),
        b' ' => (Some(KeyEvent::Space), 1),
        0x1b => decode_escape_sequence(bytes),
        b if b < 0x20 => (None, 1),
        b if b < 0x80 => (Some(KeyEvent::Char(char::from(b))), 1),
        _ => decode_utf8_char(bytes),
    }
}

fn decode_escape_sequence(bytes: &[u8]) -> (Option<KeyEvent>, usize) {
    if bytes.len() == 1 {
        return (Some(KeyEvent::Escape), 1);
    }
    match bytes[1] {
        b'[' => decode_csi(bytes),
        b'O' => {
            if bytes.len() < 3 {
                return (Some(KeyEvent::Escape), 1);
            }
            let ev = match bytes[2] {
                b'A' => Some(KeyEvent::Up),
                b'B' => Some(KeyEvent::Down),
                b'C' => Some(KeyEvent::Right),
                b'D' => Some(KeyEvent::Left),
                b'H' => Some(KeyEvent::Home),
                b'F' => Some(KeyEvent::End),
                _ => None,
            };
            (ev, 3)
        }
        _ => (Some(KeyEvent::Escape), 1),
    }
}

fn decode_csi(bytes: &[u8]) -> (Option<KeyEvent>, usize) {
    // bytes[0..2] == b"\x1b["
    let mut i = 2;
    while i < bytes.len() {
        let b = bytes[i];
        if (0x40..=0x7e).contains(&b) {
            let params = &bytes[2..i];
            let ev = match b {
                b'A' => Some(KeyEvent::Up),
                b'B' => Some(KeyEvent::Down),
                b'C' => Some(KeyEvent::Right),
                b'D' => Some(KeyEvent::Left),
                b'H' => Some(KeyEvent::Home),
                b'F' => Some(KeyEvent::End),
                b'Z' => Some(KeyEvent::BackTab),
                b'~' => {
                    let code = params.split(|&c| c == b';').next().unwrap_or(b"");
                    match code {
                        b"1" | b"7" => Some(KeyEvent::Home),
                        b"3" => Some(KeyEvent::Delete),
                        b"4" | b"8" => Some(KeyEvent::End),
                        b"5" => Some(KeyEvent::PageUp),
                        b"6" => Some(KeyEvent::PageDown),
                        _ => None,
                    }
                }
                _ => None,
            };
            return (ev, i + 1);
        }
        i += 1;
    }
    // Truncated CSI sequence; treat leading ESC cleanly so input never hangs.
    (Some(KeyEvent::Escape), 1)
}

fn decode_utf8_char(bytes: &[u8]) -> (Option<KeyEvent>, usize) {
    let max_len = bytes.len().min(4);
    for len in 1..=max_len {
        if let Ok(s) = std::str::from_utf8(&bytes[..len])
            && let Some(ch) = s.chars().next()
        {
            return (Some(KeyEvent::Char(ch)), len);
        }
    }
    (None, 1)
}

/// Step result returned by pure state machines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptStep<T> {
    /// Keep rendering and wait for further key events.
    Pending,
    /// Completed with a confirmed answer or user cancellation.
    Done(PromptOutcome<T>),
}

/// Pure single-select prompt state machine with disabled-item skipping and
/// type-to-filter search.
#[derive(Debug, Clone)]
pub struct SelectState {
    message: String,
    options: Vec<PromptOption>,
    filtered: Vec<usize>,
    cursor: usize,
    filter: String,
}

impl SelectState {
    /// Construct a single-select prompt state from [`SelectParams`].
    pub fn new(params: &SelectParams) -> Self {
        let mut state = Self {
            message: params.message.clone(),
            options: params.options.clone(),
            filtered: (0..params.options.len()).collect(),
            cursor: 0,
            filter: String::new(),
        };
        if let Some(init) = &params.initial_value
            && let Some(pos) = state
                .filtered
                .iter()
                .position(|&idx| &state.options[idx].value == init && !state.options[idx].disabled)
        {
            state.cursor = pos;
        } else {
            state.move_to_first_enabled();
        }
        state
    }

    fn move_to_first_enabled(&mut self) {
        if let Some(pos) = self
            .filtered
            .iter()
            .position(|&i| !self.options[i].disabled)
        {
            self.cursor = pos;
        } else {
            self.cursor = 0;
        }
    }

    fn move_step(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            return;
        }
        let len = self.filtered.len() as isize;
        for step in 1..=len {
            let candidate = (self.cursor as isize + delta * step).rem_euclid(len) as usize;
            let opt_idx = self.filtered[candidate];
            if !self.options[opt_idx].disabled {
                self.cursor = candidate;
                return;
            }
        }
    }

    fn rebuild_filter(&mut self) {
        let prev_opt = self.filtered.get(self.cursor).copied();
        let needle = self.filter.to_ascii_lowercase();
        self.filtered = self
            .options
            .iter()
            .enumerate()
            .filter(|(_, o)| {
                needle.is_empty()
                    || o.label.to_ascii_lowercase().contains(&needle)
                    || o.value.to_ascii_lowercase().contains(&needle)
                    || o.hint
                        .as_deref()
                        .is_some_and(|h| h.to_ascii_lowercase().contains(&needle))
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(prev) = prev_opt
            && let Some(pos) = self.filtered.iter().position(|&idx| idx == prev)
            && !self.options[prev].disabled
        {
            self.cursor = pos;
            return;
        }
        self.move_to_first_enabled();
    }

    /// Current highlighted option index inside `options`, if any enabled match exists.
    pub fn active_option(&self) -> Option<&PromptOption> {
        let idx = *self.filtered.get(self.cursor)?;
        let opt = &self.options[idx];
        (!opt.disabled).then_some(opt)
    }

    /// Current active search filter string.
    pub fn filter_text(&self) -> &str {
        &self.filter
    }

    /// Process a single [`KeyEvent`].
    pub fn handle_key(&mut self, key: KeyEvent) -> PromptStep<String> {
        match key {
            KeyEvent::CtrlC | KeyEvent::CtrlD => PromptStep::Done(PromptOutcome::Cancelled),
            KeyEvent::Escape => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild_filter();
                    PromptStep::Pending
                } else {
                    PromptStep::Done(PromptOutcome::Cancelled)
                }
            }
            KeyEvent::Up | KeyEvent::BackTab => {
                self.move_step(-1);
                PromptStep::Pending
            }
            KeyEvent::Down | KeyEvent::Tab => {
                self.move_step(1);
                PromptStep::Pending
            }
            KeyEvent::Backspace => {
                if self.filter.pop().is_some() {
                    self.rebuild_filter();
                }
                PromptStep::Pending
            }
            KeyEvent::Char(ch) if !ch.is_control() => {
                self.filter.push(ch);
                self.rebuild_filter();
                PromptStep::Pending
            }
            KeyEvent::Enter => match self.active_option() {
                Some(opt) => PromptStep::Done(PromptOutcome::Value(opt.value.clone())),
                None => PromptStep::Pending,
            },
            _ => PromptStep::Pending,
        }
    }

    /// Render the prompt state as terminal lines for redrawing.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.filter.is_empty() {
            lines.push(format!("◆ {}", self.message));
        } else {
            lines.push(format!("◆ {} [filter: {}]", self.message, self.filter));
        }
        if self.filtered.is_empty() {
            lines.push("  (no matching options)".to_owned());
            return lines;
        }
        for (pos, &idx) in self.filtered.iter().enumerate() {
            let opt = &self.options[idx];
            let active = pos == self.cursor && !opt.disabled;
            let marker = if opt.disabled {
                "-"
            } else if active {
                "●"
            } else {
                "○"
            };
            let hint = opt
                .hint
                .as_deref()
                .map_or_else(String::new, |h| format!(" ({h})"));
            let disabled_tag = if opt.disabled { " [disabled]" } else { "" };
            lines.push(format!("  {marker} {}{hint}{disabled_tag}", opt.label));
        }
        lines
    }
}

/// Pure multi-select prompt state machine with Space toggling, disabled-item
/// protection, and type-to-filter search.
#[derive(Debug, Clone)]
pub struct MultiselectState {
    message: String,
    options: Vec<PromptOption>,
    selected: Vec<bool>,
    filtered: Vec<usize>,
    cursor: usize,
    filter: String,
}

impl MultiselectState {
    /// Construct a multi-select prompt state from [`MultiselectParams`].
    pub fn new(params: &MultiselectParams) -> Self {
        let selected = params
            .options
            .iter()
            .map(|opt| !opt.disabled && params.initial_values.iter().any(|v| v == &opt.value))
            .collect();
        let mut state = Self {
            message: params.message.clone(),
            options: params.options.clone(),
            selected,
            filtered: (0..params.options.len()).collect(),
            cursor: 0,
            filter: String::new(),
        };
        state.move_to_first_enabled();
        state
    }

    fn move_to_first_enabled(&mut self) {
        if let Some(pos) = self
            .filtered
            .iter()
            .position(|&i| !self.options[i].disabled)
        {
            self.cursor = pos;
        } else {
            self.cursor = 0;
        }
    }

    fn move_step(&mut self, delta: isize) {
        if self.filtered.is_empty() {
            return;
        }
        let len = self.filtered.len() as isize;
        for step in 1..=len {
            let candidate = (self.cursor as isize + delta * step).rem_euclid(len) as usize;
            let opt_idx = self.filtered[candidate];
            if !self.options[opt_idx].disabled {
                self.cursor = candidate;
                return;
            }
        }
    }

    fn rebuild_filter(&mut self) {
        let prev_opt = self.filtered.get(self.cursor).copied();
        let needle = self.filter.to_ascii_lowercase();
        self.filtered = self
            .options
            .iter()
            .enumerate()
            .filter(|(_, o)| {
                needle.is_empty()
                    || o.label.to_ascii_lowercase().contains(&needle)
                    || o.value.to_ascii_lowercase().contains(&needle)
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(prev) = prev_opt
            && let Some(pos) = self.filtered.iter().position(|&idx| idx == prev)
            && !self.options[prev].disabled
        {
            self.cursor = pos;
            return;
        }
        self.move_to_first_enabled();
    }

    /// Values currently checked in original option order.
    pub fn selected_values(&self) -> Vec<String> {
        self.options
            .iter()
            .enumerate()
            .filter(|(i, o)| !o.disabled && self.selected[*i])
            .map(|(_, o)| o.value.clone())
            .collect()
    }

    /// Process a single [`KeyEvent`].
    pub fn handle_key(&mut self, key: KeyEvent) -> PromptStep<Vec<String>> {
        match key {
            KeyEvent::CtrlC | KeyEvent::CtrlD => PromptStep::Done(PromptOutcome::Cancelled),
            KeyEvent::Escape => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.rebuild_filter();
                    PromptStep::Pending
                } else {
                    PromptStep::Done(PromptOutcome::Cancelled)
                }
            }
            KeyEvent::Up | KeyEvent::BackTab => {
                self.move_step(-1);
                PromptStep::Pending
            }
            KeyEvent::Down | KeyEvent::Tab => {
                self.move_step(1);
                PromptStep::Pending
            }
            KeyEvent::Space => {
                if let Some(&idx) = self.filtered.get(self.cursor)
                    && !self.options[idx].disabled
                {
                    self.selected[idx] = !self.selected[idx];
                }
                PromptStep::Pending
            }
            KeyEvent::Backspace => {
                if self.filter.pop().is_some() {
                    self.rebuild_filter();
                }
                PromptStep::Pending
            }
            KeyEvent::Char(ch) if !ch.is_control() => {
                self.filter.push(ch);
                self.rebuild_filter();
                PromptStep::Pending
            }
            KeyEvent::Enter => PromptStep::Done(PromptOutcome::Value(self.selected_values())),
            _ => PromptStep::Pending,
        }
    }

    /// Render the multi-select state lines for terminal redraw.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.filter.is_empty() {
            lines.push(format!(
                "◆ {} (Space to toggle, Enter to confirm)",
                self.message
            ));
        } else {
            lines.push(format!("◆ {} [filter: {}]", self.message, self.filter));
        }
        for (pos, &idx) in self.filtered.iter().enumerate() {
            let opt = &self.options[idx];
            let cursor_mark = if pos == self.cursor && !opt.disabled {
                ">"
            } else {
                " "
            };
            let box_mark = if opt.disabled {
                "[-]"
            } else if self.selected[idx] {
                "[x]"
            } else {
                "[ ]"
            };
            lines.push(format!("{cursor_mark} {box_mark} {}", opt.label));
        }
        lines
    }
}

/// Pure text input prompt state machine with inline validation and cancellation.
#[derive(Debug, Clone)]
pub struct TextState {
    message: String,
    placeholder: Option<String>,
    chars: Vec<char>,
    cursor: usize,
    error: Option<String>,
}

impl TextState {
    /// Construct a text input state from [`TextParams`].
    pub fn new(params: &TextParams<'_>) -> Self {
        let chars: Vec<char> = params
            .initial_value
            .as_deref()
            .unwrap_or("")
            .chars()
            .collect();
        let cursor = chars.len();
        Self {
            message: params.message.clone(),
            placeholder: params.placeholder.clone(),
            chars,
            cursor,
            error: None,
        }
    }

    /// Current text buffer content.
    pub fn value(&self) -> String {
        self.chars.iter().collect()
    }

    /// Validation error message from the last rejected Enter attempt, if any.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Handle a key event, validating on `Enter` with `validate`.
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        validate: Option<ValidateFn<'_>>,
    ) -> PromptStep<String> {
        match key {
            KeyEvent::CtrlC | KeyEvent::CtrlD | KeyEvent::Escape => {
                PromptStep::Done(PromptOutcome::Cancelled)
            }
            KeyEvent::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                PromptStep::Pending
            }
            KeyEvent::Right => {
                if self.cursor < self.chars.len() {
                    self.cursor += 1;
                }
                PromptStep::Pending
            }
            KeyEvent::Home => {
                self.cursor = 0;
                PromptStep::Pending
            }
            KeyEvent::End => {
                self.cursor = self.chars.len();
                PromptStep::Pending
            }
            KeyEvent::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.chars.remove(self.cursor);
                    self.error = None;
                }
                PromptStep::Pending
            }
            KeyEvent::Delete => {
                if self.cursor < self.chars.len() {
                    self.chars.remove(self.cursor);
                    self.error = None;
                }
                PromptStep::Pending
            }
            KeyEvent::Space => {
                self.chars.insert(self.cursor, ' ');
                self.cursor += 1;
                self.error = None;
                PromptStep::Pending
            }
            KeyEvent::Char(ch) if !ch.is_control() => {
                self.chars.insert(self.cursor, ch);
                self.cursor += 1;
                self.error = None;
                PromptStep::Pending
            }
            KeyEvent::Enter => {
                let text = self.value();
                if let Some(check) = validate
                    && let Some(err) = check(&text)
                {
                    self.error = Some(err);
                    return PromptStep::Pending;
                }
                PromptStep::Done(PromptOutcome::Value(text))
            }
            _ => PromptStep::Pending,
        }
    }

    /// Render the text input state lines for terminal redraw.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = vec![format!("◆ {}", self.message)];
        let val = self.value();
        if val.is_empty()
            && let Some(ph) = &self.placeholder
        {
            lines.push(format!("  > [{ph}]"));
        } else {
            lines.push(format!("  > {val}"));
        }
        if let Some(err) = &self.error {
            lines.push(format!("  ! {err}"));
        }
        lines
    }
}

/// Pure boolean confirmation prompt state machine (`y`/`n`/arrows/Enter).
#[derive(Debug, Clone)]
pub struct ConfirmState {
    message: String,
    value: bool,
}

impl ConfirmState {
    /// Construct a confirm state from [`ConfirmParams`].
    pub fn new(params: &ConfirmParams) -> Self {
        Self {
            message: params.message.clone(),
            value: params.initial_value,
        }
    }

    /// Current selected boolean choice.
    pub fn value(&self) -> bool {
        self.value
    }

    /// Process a single [`KeyEvent`].
    pub fn handle_key(&mut self, key: KeyEvent) -> PromptStep<bool> {
        match key {
            KeyEvent::CtrlC | KeyEvent::CtrlD | KeyEvent::Escape => {
                PromptStep::Done(PromptOutcome::Cancelled)
            }
            KeyEvent::Left | KeyEvent::Right | KeyEvent::Tab | KeyEvent::BackTab => {
                self.value = !self.value;
                PromptStep::Pending
            }
            KeyEvent::Char('y' | 'Y') => {
                self.value = true;
                PromptStep::Pending
            }
            KeyEvent::Char('n' | 'N') => {
                self.value = false;
                PromptStep::Pending
            }
            KeyEvent::Enter => PromptStep::Done(PromptOutcome::Value(self.value)),
            _ => PromptStep::Pending,
        }
    }

    /// Render the confirm line for terminal redraw.
    pub fn render_lines(&self) -> Vec<String> {
        let yes = if self.value { "[Yes]" } else { " Yes " };
        let no = if !self.value { "[No]" } else { " No " };
        vec![format!("◆ {} {yes} / {no}", self.message)]
    }
}

/// Raw-TTY driver implementing [`PromptsPort`] across Unix and Windows consoles.
#[derive(Debug, Default, Clone, Copy)]
pub struct TtyPrompts;

impl TtyPrompts {
    fn redraw(out: &mut dyn Write, prev_lines: usize, lines: &[String]) -> io::Result<usize> {
        if prev_lines > 0 {
            write!(out, "\x1b[{prev_lines}A")?;
        }
        for line in lines {
            write!(out, "\r\x1b[2K{line}\r\n")?;
        }
        out.flush()?;
        Ok(lines.len())
    }

    fn clear_lines(out: &mut dyn Write, count: usize) -> io::Result<()> {
        if count == 0 {
            return Ok(());
        }
        write!(out, "\x1b[{count}A")?;
        for _ in 0..count {
            write!(out, "\r\x1b[2K\r\n")?;
        }
        write!(out, "\x1b[{count}A")?;
        out.flush()
    }

    fn run_raw_loop<S, T>(
        state: &mut S,
        render_fn: impl Fn(&S) -> Vec<String>,
        step_fn: impl Fn(&mut S, KeyEvent) -> PromptStep<T>,
        summary: impl Fn(&PromptOutcome<T>) -> String,
    ) -> io::Result<PromptOutcome<T>> {
        #[cfg(unix)]
        let _raw_guard = agent_shim_os::tty::RawModeGuard::enter_stdin()?;
        #[cfg(windows)]
        let _raw_guard = agent_shim_win::console::ConsoleRawModeGuard::enter_stdin()?;

        let mut stdout = io::stdout();
        let mut stdin = io::stdin();
        let mut rendered = Self::redraw(&mut stdout, 0, &render_fn(state))?;
        let mut buf = [0u8; 64];
        let mut pending: Vec<u8> = Vec::new();

        let outcome = loop {
            if pending.is_empty() {
                let n = match stdin.read(&mut buf) {
                    Ok(0) => break PromptOutcome::Cancelled,
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                };
                pending.extend_from_slice(&buf[..n]);
            }
            let (maybe_ev, used) = decode_key_bytes(&pending);
            pending.drain(..used.max(1));
            if let Some(ev) = maybe_ev {
                if let PromptStep::Done(done) = step_fn(state, ev) {
                    break done;
                }
                rendered = Self::redraw(&mut stdout, rendered, &render_fn(state))?;
            }
        };

        let _ = Self::clear_lines(&mut stdout, rendered);
        let summary_line = summary(&outcome);
        let _ = writeln!(stdout, "{summary_line}");
        let _ = stdout.flush();
        Ok(outcome)
    }
}

impl PromptsPort for TtyPrompts {
    fn intro(&self, message: &str) {
        println!("┌ {message}");
    }

    fn outro(&self, message: &str) {
        println!("└ {message}");
    }

    fn cancel(&self, message: &str) {
        println!("■ {message}");
    }

    fn select(&self, params: &SelectParams) -> io::Result<PromptOutcome<String>> {
        let mut state = SelectState::new(params);
        let msg = params.message.clone();
        Self::run_raw_loop(
            &mut state,
            SelectState::render_lines,
            SelectState::handle_key,
            |out| match out {
                PromptOutcome::Value(v) => format!("◇ {msg}: {v}"),
                PromptOutcome::Cancelled => format!("■ {msg} (cancelled)"),
            },
        )
    }

    fn multiselect(&self, params: &MultiselectParams) -> io::Result<PromptOutcome<Vec<String>>> {
        let mut state = MultiselectState::new(params);
        let msg = params.message.clone();
        Self::run_raw_loop(
            &mut state,
            MultiselectState::render_lines,
            MultiselectState::handle_key,
            |out| match out {
                PromptOutcome::Value(vs) => format!("◇ {msg}: {}", vs.join(", ")),
                PromptOutcome::Cancelled => format!("■ {msg} (cancelled)"),
            },
        )
    }

    fn text(&self, params: &TextParams<'_>) -> io::Result<PromptOutcome<String>> {
        let mut state = TextState::new(params);
        let msg = params.message.clone();
        let validate = params.validate;
        Self::run_raw_loop(
            &mut state,
            TextState::render_lines,
            |s, k| s.handle_key(k, validate),
            |out| match out {
                PromptOutcome::Value(v) => format!("◇ {msg}: {v}"),
                PromptOutcome::Cancelled => format!("■ {msg} (cancelled)"),
            },
        )
    }

    fn confirm(&self, params: &ConfirmParams) -> io::Result<PromptOutcome<bool>> {
        let mut state = ConfirmState::new(params);
        let msg = params.message.clone();
        Self::run_raw_loop(
            &mut state,
            ConfirmState::render_lines,
            ConfirmState::handle_key,
            |out| match out {
                PromptOutcome::Value(v) => format!("◇ {msg}: {}", if *v { "Yes" } else { "No" }),
                PromptOutcome::Cancelled => format!("■ {msg} (cancelled)"),
            },
        )
    }
}

/// Pre-scripted test answer queued into [`ScriptedPrompts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptedAnswer {
    /// Answer for `select`.
    Select(PromptOutcome<String>),
    /// Answer for `multiselect`.
    Multiselect(PromptOutcome<Vec<String>>),
    /// Answer for `text`.
    Text(PromptOutcome<String>),
    /// Answer for `confirm`.
    Confirm(PromptOutcome<bool>),
}

/// Deterministic fake implementing [`PromptsPort`] for unit tests.
#[derive(Debug, Default)]
pub struct ScriptedPrompts {
    answers: RefCell<VecDeque<ScriptedAnswer>>,
    /// Recorded lifecycle banner and prompt transcript messages.
    pub log: RefCell<Vec<String>>,
}

impl ScriptedPrompts {
    /// Create a scripted prompt double with queued answers consumed FIFO.
    pub fn with_answers(answers: Vec<ScriptedAnswer>) -> Self {
        Self {
            answers: RefCell::new(answers.into()),
            log: RefCell::new(Vec::new()),
        }
    }
}

impl PromptsPort for ScriptedPrompts {
    fn intro(&self, message: &str) {
        self.log.borrow_mut().push(format!("intro:{message}"));
    }

    fn outro(&self, message: &str) {
        self.log.borrow_mut().push(format!("outro:{message}"));
    }

    fn cancel(&self, message: &str) {
        self.log.borrow_mut().push(format!("cancel:{message}"));
    }

    fn select(&self, params: &SelectParams) -> io::Result<PromptOutcome<String>> {
        self.log
            .borrow_mut()
            .push(format!("select:{}", params.message));
        match self.answers.borrow_mut().pop_front() {
            Some(ScriptedAnswer::Select(outcome)) => Ok(outcome),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unexpected scripted answer for select: {other:?}"),
            )),
        }
    }

    fn multiselect(&self, params: &MultiselectParams) -> io::Result<PromptOutcome<Vec<String>>> {
        self.log
            .borrow_mut()
            .push(format!("multiselect:{}", params.message));
        match self.answers.borrow_mut().pop_front() {
            Some(ScriptedAnswer::Multiselect(outcome)) => Ok(outcome),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unexpected scripted answer for multiselect: {other:?}"),
            )),
        }
    }

    fn text(&self, params: &TextParams<'_>) -> io::Result<PromptOutcome<String>> {
        self.log
            .borrow_mut()
            .push(format!("text:{}", params.message));
        match self.answers.borrow_mut().pop_front() {
            Some(ScriptedAnswer::Text(outcome)) => {
                if let (PromptOutcome::Value(text), Some(check)) = (&outcome, params.validate)
                    && let Some(err) = check(text)
                {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, err));
                }
                Ok(outcome)
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unexpected scripted answer for text: {other:?}"),
            )),
        }
    }

    fn confirm(&self, params: &ConfirmParams) -> io::Result<PromptOutcome<bool>> {
        self.log
            .borrow_mut()
            .push(format!("confirm:{}", params.message));
        match self.answers.borrow_mut().pop_front() {
            Some(ScriptedAnswer::Confirm(outcome)) => Ok(outcome),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unexpected scripted answer for confirm: {other:?}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_decoder_handles_csi_ss3_controls_and_utf8() {
        assert_eq!(decode_key_bytes(b"\x1b[A"), (Some(KeyEvent::Up), 3));
        assert_eq!(decode_key_bytes(b"\x1b[1;5B"), (Some(KeyEvent::Down), 6));
        assert_eq!(decode_key_bytes(b"\x1bOC"), (Some(KeyEvent::Right), 3));
        assert_eq!(decode_key_bytes(b"\x1b[3~"), (Some(KeyEvent::Delete), 4));
        assert_eq!(decode_key_bytes(b"\x1b[Z"), (Some(KeyEvent::BackTab), 3));
        assert_eq!(decode_key_bytes(b"\x03"), (Some(KeyEvent::CtrlC), 1));
        assert_eq!(decode_key_bytes(b"\x1b"), (Some(KeyEvent::Escape), 1));
        assert_eq!(decode_key_bytes(b" "), (Some(KeyEvent::Space), 1));
        assert_eq!(
            decode_key_bytes("é!".as_bytes()),
            (Some(KeyEvent::Char('é')), 2)
        );
    }

    #[test]
    fn select_state_skips_disabled_filters_and_cancels() {
        let params = SelectParams {
            message: "Pick profile".to_owned(),
            options: vec![
                PromptOption {
                    value: "secret".to_owned(),
                    label: "secret".to_owned(),
                    hint: None,
                    disabled: true,
                },
                PromptOption::new("work", "Work account"),
                PromptOption::new("personal", "Personal"),
            ],
            initial_value: Some("personal".to_owned()),
        };
        let mut s = SelectState::new(&params);
        assert_eq!(s.active_option().unwrap().value, "personal");

        // Down wraps past disabled "secret" straight to "work".
        assert_eq!(s.handle_key(KeyEvent::Down), PromptStep::Pending);
        assert_eq!(s.active_option().unwrap().value, "work");

        // Typing filters down to "personal"; Escape clears filter first, second Escape cancels.
        s.handle_key(KeyEvent::Char('p'));
        s.handle_key(KeyEvent::Char('e'));
        assert_eq!(s.filter_text(), "pe");
        assert_eq!(s.active_option().unwrap().value, "personal");
        assert_eq!(s.handle_key(KeyEvent::Escape), PromptStep::Pending);
        assert_eq!(s.filter_text(), "");
        assert_eq!(
            s.handle_key(KeyEvent::Escape),
            PromptStep::Done(PromptOutcome::Cancelled)
        );
    }

    #[test]
    fn multiselect_toggles_preserving_order_and_respects_disabled() {
        let params = MultiselectParams {
            message: "Categories".to_owned(),
            options: vec![
                PromptOption::new("runtime", "runtime"),
                PromptOption::new("settings", "settings"),
                PromptOption {
                    value: "secret".to_owned(),
                    label: "secret".to_owned(),
                    hint: None,
                    disabled: true,
                },
            ],
            initial_values: vec!["runtime".to_owned(), "secret".to_owned()],
        };
        let mut ms = MultiselectState::new(&params);
        assert_eq!(ms.selected_values(), vec!["runtime"]);
        ms.handle_key(KeyEvent::Down);
        ms.handle_key(KeyEvent::Space);
        assert_eq!(
            ms.handle_key(KeyEvent::Enter),
            PromptStep::Done(PromptOutcome::Value(vec![
                "runtime".to_owned(),
                "settings".to_owned()
            ]))
        );
    }

    #[test]
    fn text_state_validates_rejects_and_accepts() {
        let validate = |s: &str| {
            if s.trim().is_empty() {
                Some("must not be empty".to_owned())
            } else {
                None
            }
        };
        let params = TextParams {
            message: "Identity name".to_owned(),
            placeholder: Some("work".to_owned()),
            initial_value: None,
            validate: Some(&validate),
        };
        let mut ts = TextState::new(&params);
        assert_eq!(
            ts.handle_key(KeyEvent::Enter, Some(&validate)),
            PromptStep::Pending
        );
        assert_eq!(ts.error(), Some("must not be empty"));

        ts.handle_key(KeyEvent::Char('w'), Some(&validate));
        ts.handle_key(KeyEvent::Char('o'), Some(&validate));
        assert_eq!(ts.error(), None);
        assert_eq!(
            ts.handle_key(KeyEvent::Enter, Some(&validate)),
            PromptStep::Done(PromptOutcome::Value("wo".to_owned()))
        );
    }

    #[test]
    fn confirm_state_and_scripted_prompts_work() {
        let mut cs = ConfirmState::new(&ConfirmParams {
            message: "Continue?".to_owned(),
            initial_value: false,
        });
        cs.handle_key(KeyEvent::Char('y'));
        assert_eq!(
            cs.handle_key(KeyEvent::Enter),
            PromptStep::Done(PromptOutcome::Value(true))
        );

        let scripted = ScriptedPrompts::with_answers(vec![
            ScriptedAnswer::Select(PromptOutcome::Value("work".to_owned())),
            ScriptedAnswer::Confirm(PromptOutcome::Cancelled),
        ]);
        scripted.intro("setup");
        let picked = scripted
            .select(&SelectParams {
                message: "which".to_owned(),
                options: vec![PromptOption::new("work", "work")],
                initial_value: None,
            })
            .unwrap();
        assert_eq!(picked, PromptOutcome::Value("work".to_owned()));
        assert!(
            scripted
                .confirm(&ConfirmParams {
                    message: "sure".to_owned(),
                    initial_value: true,
                })
                .unwrap()
                .is_cancel()
        );
    }
}
