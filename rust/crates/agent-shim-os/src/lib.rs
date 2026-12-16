//! The system calls the standard library lacks, behind safe functions.

pub mod fs;
pub mod ipc;
pub mod net;
pub mod process;
pub mod tty;

/// The user id this process runs as.
#[cfg(unix)]
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Whether `err` represents a path-not-found / non-directory fault.
#[cfg(unix)]
pub(crate) fn is_file_fault_not_found(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error().map(rustix::io::Errno::from_raw_os_error),
        Some(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR)
    )
}

/// Whether an operating system error code is a fault of the path itself and not of the moment: the path does not exist, a component of it is not a directory or is one where a file is wanted, a link loops, a name is too long, or it may not be reached or written.
#[cfg(unix)]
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

/// Whether an operating system error code is a fault of the path itself and not of the moment: the file or path is not found, the name is invalid or too long, a directory is where a file is wanted, or it may not be reached or written (Windows system error codes).
#[cfg(windows)]
pub fn is_file_fault(code: i32) -> bool {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PATH_NOT_FOUND: i32 = 3;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_WRITE_PROTECT: i32 = 19;
    const ERROR_INVALID_NAME: i32 = 123;
    const ERROR_FILENAME_EXCED_RANGE: i32 = 206;
    const ERROR_DIRECTORY: i32 = 267;
    [
        ERROR_FILE_NOT_FOUND,
        ERROR_PATH_NOT_FOUND,
        ERROR_ACCESS_DENIED,
        ERROR_WRITE_PROTECT,
        ERROR_INVALID_NAME,
        ERROR_FILENAME_EXCED_RANGE,
        ERROR_DIRECTORY,
    ]
    .contains(&code)
}
