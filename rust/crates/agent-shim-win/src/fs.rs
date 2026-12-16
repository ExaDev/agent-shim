//! Windows file-identity wrappers (`CreateFileW` + `GetFileInformationByHandle`)
//! for cross-platform `same_directory` / hard-link / case-insensitive comparison.

/// Unique on-disk identity of a Windows file or directory (`dwVolumeSerialNumber`
/// plus combined 64-bit `nFileIndexHigh`/`nFileIndexLow`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    /// Volume serial number of the filesystem hosting the entry.
    pub volume_serial: u32,
    /// 64-bit NTFS/ReFS file index (`(high << 32) | low`).
    pub file_index: u64,
}

/// Assemble [`FileIdentity`] from Win32 `BY_HANDLE_FILE_INFORMATION` parts.
pub fn file_identity_from_parts(
    volume_serial: u32,
    index_high: u32,
    index_low: u32,
) -> FileIdentity {
    FileIdentity {
        volume_serial,
        file_index: (u64::from(index_high) << 32) | u64::from(index_low),
    }
}

/// Encode a UTF-8 string into a NUL-terminated UTF-16 buffer for Win32 `*W` APIs.
pub fn encode_wide_nul(text: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    wide
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING,
    };

    use super::{FileIdentity, file_identity_from_parts};

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is an open Win32 handle owned by this guard.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// Query volume serial and 64-bit file index for file or directory `path`.
    ///
    /// Opens with `0` desired access and `FILE_FLAG_BACKUP_SEMANTICS` so
    /// directories and locked files can be queried safely.
    pub fn file_identity(path: &Path) -> io::Result<FileIdentity> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        // SAFETY: `wide` is NUL-terminated for the call duration, and zero desired
        // access avoids interfering with file locks.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let guard = HandleGuard(handle);
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `guard.0` is a valid open handle and `info` is stack-allocated.
        let ok = unsafe { GetFileInformationByHandle(guard.0, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file_identity_from_parts(
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }
}

#[cfg(windows)]
pub use imp::file_identity;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_identity_combines_high_and_low_words() {
        let id = file_identity_from_parts(0x1234_5678, 0x0000_0002, 0xABCD_0001);
        assert_eq!(id.volume_serial, 0x1234_5678);
        assert_eq!(id.file_index, 0x0000_0002_ABCD_0001);
    }

    #[test]
    fn encode_wide_nul_appends_terminator() {
        let encoded = encode_wide_nul("C:\\tmp");
        assert_eq!(encoded.last(), Some(&0));
        assert_eq!(encoded.len(), 7);
    }
}
