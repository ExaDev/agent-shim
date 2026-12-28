//! Token-saving settings inside the global `headroom` config block and their deterministic CLI/env/hash translation.

use std::collections::BTreeMap;

use agent_shim_core::numbers::js_number_string;
use agent_shim_core::sha256::{hex, sha256};
use serde_json::{Map, Value};

/// Configured compression trade-off mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadroomMode {
    Cache,
    Token,
}

impl HeadroomMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cache => "cache",
            Self::Token => "token",
        }
    }

    fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "cache" => Some(Self::Cache),
            "token" => Some(Self::Token),
            _ => None,
        }
    }
}

/// Configured context compaction/content-recovery mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadroomCcr {
    Default,
    Lossless,
    None,
}

impl HeadroomCcr {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Lossless => "lossless",
            Self::None => "none",
        }
    }

    fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "default" => Some(Self::Default),
            "lossless" => Some(Self::Lossless),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// Release channel controlling experimental headroom flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadroomRolloutChannel {
    Beta,
    Canary,
    Dev,
}

impl HeadroomRolloutChannel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Beta => "beta",
            Self::Canary => "canary",
            Self::Dev => "dev",
        }
    }

    fn from_str(raw: &str) -> Option<Self> {
        match raw {
            "beta" => Some(Self::Beta),
            "canary" => Some(Self::Canary),
            "dev" => Some(Self::Dev),
            _ => None,
        }
    }
}

/// Full `headroom` section from global `config.json`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeadroomGlobalConfig {
    pub source: Option<String>,
    pub idle_shutdown_minutes: Option<u64>,
    pub mode: Option<HeadroomMode>,
    pub target_ratio: Option<f64>,
    pub ccr: Option<HeadroomCcr>,
    pub rollout_channel: Option<HeadroomRolloutChannel>,
    pub intercept_tool_results: Option<bool>,
    pub read_maturation: Option<bool>,
}

impl HeadroomGlobalConfig {
    /// Reads the `headroom` block from a validated global config object (returning defaults when absent).
    #[must_use]
    pub fn from_global_config(global: Option<&Value>) -> Self {
        let Some(headroom) = global.and_then(|v| v.get("headroom")) else {
            return Self::default();
        };
        Self::from_json(headroom)
    }

    /// Reads fields from a `headroom` JSON object, ignoring unrecognized or mismatched values.
    #[must_use]
    pub fn from_json(value: &Value) -> Self {
        let Some(obj) = value.as_object() else {
            return Self::default();
        };
        Self {
            source: obj.get("source").and_then(Value::as_str).map(str::to_owned),
            idle_shutdown_minutes: obj.get("idleShutdownMinutes").and_then(Value::as_u64),
            mode: obj
                .get("mode")
                .and_then(Value::as_str)
                .and_then(HeadroomMode::from_str),
            target_ratio: obj
                .get("targetRatio")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite()),
            ccr: obj
                .get("ccr")
                .and_then(Value::as_str)
                .and_then(HeadroomCcr::from_str),
            rollout_channel: obj
                .get("rolloutChannel")
                .and_then(Value::as_str)
                .and_then(HeadroomRolloutChannel::from_str),
            intercept_tool_results: obj.get("interceptToolResults").and_then(Value::as_bool),
            read_maturation: obj.get("readMaturation").and_then(Value::as_bool),
        }
    }
}

/// Token-saving settings passed to `headroom proxy`, excluding `source` and `idleShutdownMinutes`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeadroomSettings {
    pub mode: Option<HeadroomMode>,
    pub target_ratio: Option<f64>,
    pub ccr: Option<HeadroomCcr>,
    pub rollout_channel: Option<HeadroomRolloutChannel>,
    pub intercept_tool_results: Option<bool>,
    pub read_maturation: Option<bool>,
}

impl HeadroomSettings {
    /// Serializes populated settings into a camelCase JSON object matching agent-shim 18's `HeadroomSettings`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(mode) = self.mode {
            obj.insert("mode".to_owned(), Value::String(mode.as_str().to_owned()));
        }
        if let Some(ratio) = self.target_ratio {
            obj.insert("targetRatio".to_owned(), Value::from(ratio));
        }
        if let Some(ccr) = self.ccr {
            obj.insert("ccr".to_owned(), Value::String(ccr.as_str().to_owned()));
        }
        if let Some(ch) = self.rollout_channel {
            obj.insert(
                "rolloutChannel".to_owned(),
                Value::String(ch.as_str().to_owned()),
            );
        }
        if let Some(intercept) = self.intercept_tool_results {
            obj.insert("interceptToolResults".to_owned(), Value::Bool(intercept));
        }
        if let Some(maturation) = self.read_maturation {
            obj.insert("readMaturation".to_owned(), Value::Bool(maturation));
        }
        Value::Object(obj)
    }

    /// Formats set entries for `headroom status` output (`<key> <value>`).
    #[must_use]
    pub fn format_entries(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(mode) = self.mode {
            out.push(format!("mode {}", mode.as_str()));
        }
        if let Some(ratio) = self.target_ratio {
            out.push(format!("targetRatio {}", js_number_string(ratio)));
        }
        if let Some(ccr) = self.ccr {
            out.push(format!("ccr {}", ccr.as_str()));
        }
        if let Some(ch) = self.rollout_channel {
            out.push(format!("rolloutChannel {}", ch.as_str()));
        }
        if let Some(intercept) = self.intercept_tool_results {
            out.push(format!("interceptToolResults {intercept}"));
        }
        if let Some(maturation) = self.read_maturation {
            out.push(format!("readMaturation {maturation}"));
        }
        out
    }
}

/// Extracts only token-saving settings from a `headroom` config block.
#[must_use]
pub const fn settings_of(config: &HeadroomGlobalConfig) -> HeadroomSettings {
    HeadroomSettings {
        mode: config.mode,
        target_ratio: config.target_ratio,
        ccr: config.ccr,
        rollout_channel: config.rollout_channel,
        intercept_tool_results: config.intercept_tool_results,
        read_maturation: config.read_maturation,
    }
}

/// Translates configured settings into `headroom proxy` CLI arguments.
#[must_use]
pub fn settings_args(settings: &HeadroomSettings) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(mode) = settings.mode {
        args.push("--mode".to_owned());
        args.push(mode.as_str().to_owned());
    }
    if let Some(ratio) = settings.target_ratio {
        args.push("--target-ratio".to_owned());
        args.push(js_number_string(ratio));
    }
    match settings.ccr {
        Some(HeadroomCcr::Lossless) => args.push("--lossless".to_owned()),
        Some(HeadroomCcr::None) => args.push("--no-ccr".to_owned()),
        Some(HeadroomCcr::Default) | None => {}
    }
    if settings.intercept_tool_results == Some(true) {
        args.push("--intercept-tool-results".to_owned());
    }
    if settings.read_maturation == Some(true) {
        args.push("--read-maturation".to_owned());
    }
    args
}

/// Translates configured settings into environment variables for `headroom proxy`.
#[must_use]
pub fn settings_env(settings: &HeadroomSettings) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if let Some(channel) = settings.rollout_channel {
        env.insert(
            "HEADROOM_ROLLOUT_CHANNEL".to_owned(),
            channel.as_str().to_owned(),
        );
    }
    env
}

/// Computes the deterministic SHA-256 hex digest used for headroom settings drift detection.
#[must_use]
pub fn hash_settings(settings: &HeadroomSettings) -> String {
    let env_json =
        serde_json::to_string(&settings_env(settings)).unwrap_or_else(|_| "{}".to_owned());
    let mut parts = settings_args(settings);
    parts.push(env_json);
    let payload = serde_json::to_string(&parts).unwrap_or_else(|_| "[]".to_owned());
    hex(&sha256(payload.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_args_match_ts_flags_and_omits_defaults() {
        assert!(settings_args(&HeadroomSettings::default()).is_empty());
        assert!(
            settings_args(&HeadroomSettings {
                ccr: Some(HeadroomCcr::Default),
                ..HeadroomSettings::default()
            })
            .is_empty()
        );
        assert_eq!(
            settings_args(&HeadroomSettings {
                mode: Some(HeadroomMode::Token),
                target_ratio: Some(0.4),
                ..HeadroomSettings::default()
            }),
            vec!["--mode", "token", "--target-ratio", "0.4"]
        );
        assert_eq!(
            settings_args(&HeadroomSettings {
                ccr: Some(HeadroomCcr::Lossless),
                ..HeadroomSettings::default()
            }),
            vec!["--lossless"]
        );
        assert_eq!(
            settings_args(&HeadroomSettings {
                ccr: Some(HeadroomCcr::None),
                ..HeadroomSettings::default()
            }),
            vec!["--no-ccr"]
        );
        assert_eq!(
            settings_args(&HeadroomSettings {
                rollout_channel: Some(HeadroomRolloutChannel::Dev),
                intercept_tool_results: Some(true),
                read_maturation: Some(true),
                ..HeadroomSettings::default()
            }),
            vec!["--intercept-tool-results", "--read-maturation"]
        );
        assert!(
            settings_args(&HeadroomSettings {
                intercept_tool_results: Some(false),
                read_maturation: Some(false),
                ..HeadroomSettings::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn settings_env_and_hash_settings_match_ts_behavior() {
        assert!(settings_env(&HeadroomSettings::default()).is_empty());
        let env = settings_env(&HeadroomSettings {
            mode: Some(HeadroomMode::Token),
            rollout_channel: Some(HeadroomRolloutChannel::Beta),
            ..HeadroomSettings::default()
        });
        assert_eq!(
            env.get("HEADROOM_ROLLOUT_CHANNEL").map(String::as_str),
            Some("beta")
        );

        let a = HeadroomSettings {
            mode: Some(HeadroomMode::Token),
            ccr: Some(HeadroomCcr::Lossless),
            ..HeadroomSettings::default()
        };
        let b = HeadroomSettings::from_json_compat_test();
        assert_eq!(hash_settings(&a), hash_settings(&b));
        assert_ne!(
            hash_settings(&HeadroomSettings {
                mode: Some(HeadroomMode::Token),
                ..HeadroomSettings::default()
            }),
            hash_settings(&HeadroomSettings {
                mode: Some(HeadroomMode::Cache),
                ..HeadroomSettings::default()
            })
        );
        assert_ne!(
            hash_settings(&HeadroomSettings {
                rollout_channel: Some(HeadroomRolloutChannel::Beta),
                ..HeadroomSettings::default()
            }),
            hash_settings(&HeadroomSettings::default())
        );

        let cfg = HeadroomGlobalConfig::from_json(&json!({
            "source": "x",
            "idleShutdownMinutes": 5,
            "mode": "cache",
        }));
        assert_eq!(
            settings_of(&cfg),
            HeadroomSettings {
                mode: Some(HeadroomMode::Cache),
                ..HeadroomSettings::default()
            }
        );
    }

    impl HeadroomSettings {
        fn from_json_compat_test() -> Self {
            settings_of(&HeadroomGlobalConfig::from_json(&json!({
                "ccr": "lossless",
                "mode": "token",
            })))
        }
    }
}
