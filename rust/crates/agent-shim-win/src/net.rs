//! Windows networking FFI wrappers: WinSock `WSAEACCES` excluded-port
//! detection and `GetNetworkParams` system DNS resolver discovery.

use std::io;
use std::net::IpAddr;

/// WinSock `WSAEACCES` (`10013`) error code reported on Windows when a source
/// port falls into a Hyper-V/WinNAT dynamically excluded port range.
pub const WSAEACCES_CODE: i32 = 10013;

/// Return `true` if Win32 error code `code` matches `WSAEACCES` (`10013`).
pub fn is_excluded_port_error_code(code: i32) -> bool {
    code == WSAEACCES_CODE
}

/// Return `true` if `err` indicates a Windows source-port bind exclusion (`WSAEACCES`)
/// or standard address-in-use/permission refusal.
pub fn is_excluded_port_error(err: &io::Error) -> bool {
    err.raw_os_error().is_some_and(is_excluded_port_error_code)
        || matches!(
            err.kind(),
            io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
        )
}

/// Parse a NUL-terminated fixed C `IP_ADDRESS_STRING.String` (`[i8]`) buffer
/// into an `IpAddr`, rejecting empty or unspecified (`0.0.0.0` / `::`) strings.
pub fn parse_c_ip_string(raw: &[i8]) -> Option<IpAddr> {
    let mut bytes = Vec::with_capacity(raw.len());
    for &ch in raw {
        if ch == 0 {
            break;
        }
        bytes.push(ch as u8);
    }
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let addr: IpAddr = text.parse().ok()?;
    if addr.is_unspecified() {
        return None;
    }
    Some(addr)
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::net::IpAddr;

    use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FIXED_INFO_W2KSP1, GetNetworkParams, IP_ADDR_STRING,
    };

    use super::parse_c_ip_string;

    const MAX_DNS_NODES: usize = 64;

    /// Query Windows system DNS server IP addresses via `iphlpapi::GetNetworkParams`.
    pub fn system_dns_servers() -> io::Result<Vec<IpAddr>> {
        let mut buf_len: u32 = 0;
        // SAFETY: Passing null output buffer with zero `buf_len` queries required size.
        let first = unsafe { GetNetworkParams(std::ptr::null_mut(), &mut buf_len) };
        if first != ERROR_BUFFER_OVERFLOW && first != 0 {
            return Err(io::Error::from_raw_os_error(first as i32));
        }
        let min_bytes = std::mem::size_of::<FIXED_INFO_W2KSP1>();
        let alloc_bytes = (buf_len as usize).max(min_bytes);
        // Allocate in `u64` words so pointer fields inside `FIXED_INFO_W2KSP1` are aligned.
        let mut storage = vec![0u64; alloc_bytes.div_ceil(std::mem::size_of::<u64>())];
        let mut actual_len = u32::try_from(alloc_bytes).unwrap_or(u32::MAX);
        let ptr = storage.as_mut_ptr().cast::<FIXED_INFO_W2KSP1>();

        // SAFETY: `ptr` is 8-byte aligned and points to `actual_len` bytes of allocated storage.
        let status = unsafe { GetNetworkParams(ptr, &mut actual_len) };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }

        // SAFETY: `GetNetworkParams` succeeded and initialized `FIXED_INFO_W2KSP1` at `ptr`.
        let fixed = unsafe { *ptr };
        let mut servers = Vec::new();
        if let Some(ip) = parse_c_ip_string(&fixed.DnsServerList.IpAddress.String) {
            servers.push(ip);
        }

        let mut next: *const IP_ADDR_STRING = fixed.DnsServerList.Next;
        let mut steps = 0usize;
        while !next.is_null() && steps < MAX_DNS_NODES {
            steps += 1;
            // SAFETY: `next` came from a valid node within the `GetNetworkParams` buffer.
            let node = unsafe { *next };
            if let Some(ip) = parse_c_ip_string(&node.IpAddress.String)
                && !servers.contains(&ip)
            {
                servers.push(ip);
            }
            next = node.Next;
        }
        Ok(servers)
    }
}

#[cfg(windows)]
pub use imp::system_dns_servers;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn to_i8_16(s: &str) -> [i8; 16] {
        let mut buf = [0i8; 16];
        for (slot, b) in buf.iter_mut().zip(s.as_bytes()) {
            *slot = *b as i8;
        }
        buf
    }

    #[test]
    fn excluded_port_error_recognizes_wsaeacces() {
        assert!(is_excluded_port_error_code(10013));
        assert!(!is_excluded_port_error_code(10048));
        let err = io::Error::from_raw_os_error(10013);
        assert!(is_excluded_port_error(&err));
    }

    #[test]
    fn parse_c_ip_string_handles_valid_empty_and_unspecified() {
        assert_eq!(
            parse_c_ip_string(&to_i8_16("1.1.1.1")),
            Some(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)))
        );
        assert_eq!(parse_c_ip_string(&to_i8_16("0.0.0.0")), None);
        assert_eq!(parse_c_ip_string(&to_i8_16("")), None);
        assert_eq!(parse_c_ip_string(&to_i8_16("not-an-ip")), None);
    }
}
