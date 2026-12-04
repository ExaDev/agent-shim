//! The system calls the standard library lacks, behind safe functions.

/// The user id this process runs as.
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}
