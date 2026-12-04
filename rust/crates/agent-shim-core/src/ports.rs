//! What the statusline reads from the machine it runs on, so an element stays a pure function of its input and a test hands it a fake. Each method reports a failure as `None` and never panics: a statusline that cannot read something draws what it can.

/// What lies at a path, without following a final symbolic link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
    /// A symbolic link, a FIFO, a socket or anything else that is neither a directory nor a regular file.
    Other,
}

/// Up to the bytes asked for of a file from a byte, with the file's whole size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRange {
    pub size: u64,
    pub bytes: Vec<u8>,
}

/// The machine, as the statusline's elements see it.
pub trait Ports {
    /// The standard output of a program run in `cwd`, or `None` when it fails, outruns the time the statusline allows a program, or writes more than it may. No shell ever interprets the arguments.
    fn run(&self, file: &str, args: &[&str], cwd: &str) -> Option<String>;
    /// The same as `run`, for a program the person chose: its output is captured in a size-limited file instead of a pipe, so a process it leaves running cannot hold the call.
    fn run_in_file(&self, file: &str, args: &[&str], cwd: &str) -> Option<String>;
    /// The directory the statusline treats as home.
    fn home_directory(&self) -> String;
    /// What lies at `path`, without following a final symbolic link, or `None` when nothing does.
    fn entry_kind(&self, path: &str) -> Option<EntryKind>;
    /// `path` with every symbolic link resolved, or `None` when it does not exist.
    fn real_path(&self, path: &str) -> Option<String>;
    /// Up to `length` bytes of a file from byte `start`, with the file's whole size, or `None` when it cannot be read or is not a regular file once a final symbolic link is followed.
    fn read_range(&self, path: &str, start: u64, length: u64) -> Option<FileRange>;
    /// The text of a file, or `None` when it cannot be read.
    fn read_text(&self, path: &str) -> Option<String>;
    /// The size in bytes of the regular file at `path`, a final symbolic link followed, or `None` when nothing is there or it is not a regular file. The file is not opened.
    fn file_size(&self, path: &str) -> Option<u64>;
    /// The names of a directory's entries, or `None` when it cannot be listed.
    fn list_directory(&self, path: &str) -> Option<Vec<String>>;
    /// Replaces a file's text, creating its directories, so a reader never sees half of it. A failure to write is dropped, leaving the file as it was for the next write to replace.
    fn write_text(&self, path: &str, text: &str);
    /// Removes a file or a directory with everything beneath it. A failure is dropped, like a failed write.
    fn remove_path(&self, path: &str);
    /// The directory the statusline keeps its own state in, which it may create and rewrite whenever it is gone.
    fn state_directory(&self) -> String;
    /// `path` resolved against the directory the statusline runs in: the text alone, with nothing looked up on the file system (an absolute path is only normalised).
    fn absolute_path(&self, path: &str) -> String;
    /// The local calendar day `now_ms` falls on in the machine's time zone, as `YYYY-MM-DD`.
    fn local_day(&self, now_ms: f64) -> String;
    /// When the file at `path` was last modified, in milliseconds since the epoch, or `None` when it cannot be read.
    fn modified_at_ms(&self, path: &str) -> Option<f64>;
}
