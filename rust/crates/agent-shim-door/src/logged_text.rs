//! Log-safe truncation and Unicode-control escaping matching `src/frontdoor/loggedText.ts`.

pub use agent_shim_core::launcher_core::catalogue::{
    MAX_LOGGED_TEXT_CHARS, holds_unsafe_character, quoted_for_log,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexports_safe_log_quoting_matching_ts() {
        assert_eq!(MAX_LOGGED_TEXT_CHARS, 64);
        assert!(holds_unsafe_character("hello\x1b[31mworld"));
        assert!(holds_unsafe_character("line\u{2028}sep"));
        assert!(!holds_unsafe_character("claude-sonnet-4-6"));
        assert_eq!(quoted_for_log("a\u{2028}b\u{007f}"), "\"a\\u2028b\\u007f\"");
    }
}
