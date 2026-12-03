//! What the statusline reads from the machine it runs on, so an element stays a pure function of its input and a test hands it a fake. Each method reports a failure as `None` and never panics: a statusline that cannot read something draws what it can.

/// What lies at a path, without following a final symbolic link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
    /// A symbolic link, a FIFO, a socket or anything else that is neither a directory nor a regular file.
    Other,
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
    /// When the file at `path` was last modified, in milliseconds since the epoch, or `None` when it cannot be read.
    fn modified_at_ms(&self, path: &str) -> Option<f64>;
}
