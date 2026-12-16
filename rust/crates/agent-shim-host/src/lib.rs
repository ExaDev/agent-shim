//! What the host machine knows that pure code cannot: the time zone database and the locale's own time and date patterns.

pub mod anchor;
pub mod keychain;
mod real_machine;
mod real_ports;
pub mod tty_prompts;
mod wall_clock;
pub mod watcher;
mod web_url;

pub use anchor::{
    ANCHOR_SYNTAX, Anchor, AnchorError, WEEKDAYS, anchor_instants, due_anchor, format_anchor,
    machine_time_zone, parse_anchor, wall_time_to_utc_ms, zone_offset_ms,
};
pub use keychain::{
    GO_KEYRING_BASE64_PREFIX, INTERACTIVE_LINE_LIMIT, KEYCHAIN_CACHE_SERVICE,
    KEYCHAIN_ITEM_NOT_FOUND_STATUS, KeychainError, KeychainErrorKind, KeychainLoginPlan,
    RealSecurityRunner, SecurityOutput, SecurityRunner, build_security_add_command,
    claude_code_keychain_service, copy_keychain_login, delete_generic_password,
    has_claude_code_login, keychain_delete_command, lookup_attributes,
    parse_security_password_stderr, parse_security_plain_account, plan_keychain_login,
    read_generic_password, require_no_leftover_keychain_login, unpack_keyring_token,
    write_generic_password,
};
pub use real_machine::{
    RealSocketTrust, UnixHeadroomGet, ignores_case, locale_of, memory_use, same_directory,
    time_zone_of,
};
pub use real_ports::RealPorts;
pub use tty_prompts::{
    ConfirmParams, ConfirmState, KeyEvent, MultiselectParams, MultiselectState, PromptOption,
    PromptOutcome, PromptStep, PromptsPort, ScriptedAnswer, ScriptedPrompts, SelectParams,
    SelectState, TextParams, TextState, TtyPrompts, ValidateFn, decode_key_bytes,
};
pub use wall_clock::{
    ClockError, HourCycle, WallClock, format_wall_clock, is_time_zone, local_day,
};
pub use watcher::{DEFAULT_POLL_INTERVAL, DirectorySnapshot, DirectoryWatcher, EntryStamp};
pub use web_url::{
    ParsedWebUrl, canonical_ipv6_literal, canonical_request_target, dial_target_of,
    domain_to_ascii, parse_url, parse_web_url, resolve_web_url,
};
