//! The system calls the standard library lacks, behind safe functions.

/// The user id this process runs as.
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Whether an operating system error code is a fault of the path itself and not of the moment: the path does not exist, a component of it is not a directory or is one where a file is wanted, a link loops, a name is too long, or it may not be reached or written.
pub fn is_file_fault(code: i32) -> bool {
    use rustix::io::Errno;
    let error = Errno::from_raw_os_error(code);
    [
        Errno::NOENT,
        Errno::NOTDIR,
        Errno::ISDIR,
        Errno::LOOP,
        Errno::NAMETOOLONG,
        Errno::ACCESS,
        Errno::PERM,
        Errno::ROFS,
    ]
    .contains(&error)
}
