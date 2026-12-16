//! Bounded FIFO store of Gemini thought signatures keyed by synthesized `tool_use` id.

use std::collections::{BTreeMap, VecDeque};

/// Documented backend bypass value sent when no signature was remembered for a historical tool call.
pub const UNVERIFIED_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

/// Maximum number of remembered tool call signatures before oldest entries evict in FIFO order.
pub const MAX_REMEMBERED_SIGNATURES: usize = 1024;

/// Process-lifetime bounded signature store (explicitly owned rather than global state so
/// translation and relay helpers stay pure and thread-safe).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureStore {
    order: VecDeque<String>,
    signatures: BTreeMap<String, String>,
    capacity: usize,
}

impl SignatureStore {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(MAX_REMEMBERED_SIGNATURES)
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            order: VecDeque::new(),
            signatures: BTreeMap::new(),
            capacity: capacity.max(1),
        }
    }

    /// Associates `signature` with `tool_use_id`, evicting the oldest entry if above capacity.
    pub fn remember(&mut self, tool_use_id: impl Into<String>, signature: impl Into<String>) {
        let id = tool_use_id.into();
        let sig = signature.into();
        if !self.signatures.contains_key(&id) {
            self.order.push_back(id.clone());
        }
        self.signatures.insert(id, sig);
        while self.signatures.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.signatures.remove(&oldest);
        }
    }

    /// Returns the remembered signature for `tool_use_id`, if present.
    #[must_use]
    pub fn get(&self, tool_use_id: &str) -> Option<&str> {
        self.signatures.get(tool_use_id).map(String::as_str)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.signatures.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.signatures.is_empty()
    }
}
