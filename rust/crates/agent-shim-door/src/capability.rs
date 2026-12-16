//! Launch capability presentation and constant-time SHA-256 matching
//! `src/frontdoor/capability.ts`.

pub use agent_shim_core::launcher_core::flags::{
    CONNECT_PROXY_REALM, CONNECT_PROXY_USER, capability_from_proxy_authorization, connect_proxy_url,
};
use agent_shim_net::http_server::constant_time_sha256_eq;

/// Checks whether `presented` matches any token in `live` in constant time, visiting every
/// candidate token without early exit on match or length difference.
#[must_use]
pub fn is_live_capability(presented: &str, live: &[&str]) -> bool {
    let mut matched = false;
    for &token in live {
        let equal = constant_time_sha256_eq(presented, token);
        matched = equal || matched;
    }
    matched
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_url_basic_auth_and_constant_time_check_match_ts() {
        let url = connect_proxy_url(18080, "tok/with:special?chars");
        assert_eq!(
            url,
            "http://agent-shim:tok%2Fwith%3Aspecial%3Fchars@127.0.0.1:18080"
        );
        assert_eq!(CONNECT_PROXY_REALM, "agent-shim front door");

        // `agent-shim:p@ss:word` base64 = YWdlbnQtc2hpbTpwQHNzOndvcmQ=
        assert_eq!(
            capability_from_proxy_authorization("basic YWdlbnQtc2hpbTpwQHNzOndvcmQ=").as_deref(),
            Some("p@ss:word")
        );
        assert_eq!(capability_from_proxy_authorization("Bearer token123"), None);
        // Empty password refused
        assert_eq!(
            capability_from_proxy_authorization("Basic YWdlbnQtc2hpbTo="),
            None
        );

        assert!(is_live_capability("secret-2", &["secret-1", "secret-2"]));
        assert!(!is_live_capability("secret-3", &["secret-1", "secret-2"]));
        assert!(!is_live_capability("secret-1", &[]));
    }
}
