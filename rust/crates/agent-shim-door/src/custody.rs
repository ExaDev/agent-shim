//! Thread-safe in-memory credential custody while provider requests cross the headroom hop
//! matching `src/frontdoor/custody.ts`.

use std::collections::HashMap;
use std::sync::Mutex;

use http::HeaderMap;
use http::header::{HeaderName, HeaderValue};

const CREDENTIAL_HEADER_NAMES: [&str; 2] = ["authorization", "x-api-key"];

/// Placeholder value replacing real credentials across the headroom hop and direct return leg.
pub const SEQUESTERED_CREDENTIAL: &str = "agent-shim-sequestered";

/// Captured credential header values held in memory for one active headroom hop.
pub type HeldCredentials = Vec<(HeaderName, Vec<HeaderValue>)>;

/// Output of [`CredentialCustody::sequester`]: the opaque hop ID and placeholder-swapped headers.
#[derive(Clone, Debug)]
pub struct SequesteredHeaders {
    pub hop_id: String,
    pub headers: HeaderMap,
}

struct HeldEntry {
    provider: String,
    credentials: HeldCredentials,
}

/// Holds a provider session's real `authorization` / `x-api-key` headers in memory behind a random
/// unguessable hop ID while the request travels through headroom and returns to the direct listener.
pub struct CredentialCustody {
    random_id: Box<dyn Fn() -> String + Send + Sync>,
    held: Mutex<HashMap<String, HeldEntry>>,
}

impl std::fmt::Debug for CredentialCustody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.held.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("CredentialCustody")
            .field("held_count", &count)
            .finish_non_exhaustive()
    }
}

impl Default for CredentialCustody {
    fn default() -> Self {
        Self::new()
    }
}

fn placeholder_value(lower_name: &str, original: &HeaderValue) -> HeaderValue {
    if lower_name == "authorization"
        && let Ok(text) = original.to_str()
        && let Some(space) = text.find(' ')
        && let Ok(hv) =
            HeaderValue::from_str(&format!("{} {SEQUESTERED_CREDENTIAL}", &text[..space]))
    {
        return hv;
    }
    HeaderValue::from_static(SEQUESTERED_CREDENTIAL)
}

impl CredentialCustody {
    /// Creates an empty custody store backed by `ring`-sourced RFC 4122 UUID v4 hop IDs.
    #[must_use]
    pub fn new() -> Self {
        Self::with_id_generator(Box::new(agent_shim_net::http_server::random_uuid_v4))
    }

    /// Creates an empty custody store using a custom hop-ID generator (for deterministic tests).
    #[must_use]
    pub fn with_id_generator(random_id: Box<dyn Fn() -> String + Send + Sync>) -> Self {
        Self {
            random_id,
            held: Mutex::new(HashMap::new()),
        }
    }

    /// Takes custody of `headers`' credential headers for one hop to `provider`, returning a fresh
    /// `hop_id` and headers with credential values replaced by placeholders.
    #[must_use]
    pub fn sequester(&self, headers: &HeaderMap, provider: &str) -> SequesteredHeaders {
        let hop_id = (self.random_id)();
        let mut outgoing = HeaderMap::with_capacity(headers.len());
        let mut captured: HashMap<HeaderName, Vec<HeaderValue>> = HashMap::new();

        for (name, value) in headers {
            let lower = name.as_str();
            if CREDENTIAL_HEADER_NAMES.contains(&lower) {
                captured
                    .entry(name.clone())
                    .or_default()
                    .push(value.clone());
                outgoing.append(name.clone(), placeholder_value(lower, value));
            } else {
                outgoing.append(name.clone(), value.clone());
            }
        }

        let credentials: HeldCredentials = captured.into_iter().collect();
        if let Ok(mut guard) = self.held.lock() {
            guard.insert(
                hop_id.clone(),
                HeldEntry {
                    provider: provider.to_owned(),
                    credentials,
                },
            );
        }
        SequesteredHeaders {
            hop_id,
            headers: outgoing,
        }
    }

    /// Ends custody for `hop_id` so subsequent `redeem` calls return `None`. Idempotent.
    pub fn release(&self, hop_id: &str) {
        if let Ok(mut guard) = self.held.lock() {
            guard.remove(hop_id);
        }
    }

    /// Redeems held credential headers for `hop_id` iff active and bound to `provider`.
    #[must_use]
    pub fn redeem(&self, hop_id: &str, provider: &str) -> Option<HeldCredentials> {
        let guard = self.held.lock().ok()?;
        let entry = guard.get(hop_id)?;
        (entry.provider == provider).then(|| entry.credentials.clone())
    }
}

/// Drops any inbound `authorization` / `x-api-key` headers from `headers` (placeholders or anything
/// else sent across the plain-HTTP hop) and inserts the real held `credentials` verbatim.
#[must_use]
pub fn restore_credentials(headers: &HeaderMap, credentials: &HeldCredentials) -> HeaderMap {
    let mut restored = HeaderMap::with_capacity(headers.len() + credentials.len());
    for (name, value) in headers {
        if !CREDENTIAL_HEADER_NAMES.contains(&name.as_str()) {
            restored.append(name.clone(), value.clone());
        }
    }
    for (name, values) in credentials {
        for value in values {
            restored.append(name.clone(), value.clone());
        }
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn sequester_redeem_restore_and_release_enforces_provider_match_and_scheme_preservation() {
        let seq = Arc::new(AtomicUsize::new(0));
        let seq_fn = Arc::clone(&seq);
        let custody = CredentialCustody::with_id_generator(Box::new(move || {
            let n = seq_fn.fetch_add(1, Ordering::Relaxed) + 1;
            format!("hop-{n}")
        }));

        let mut req_headers = HeaderMap::new();
        req_headers.insert("authorization", HeaderValue::from_static("Bearer real-jwt"));
        req_headers.insert("x-api-key", HeaderValue::from_static("sk-real-key"));
        req_headers.insert("content-type", HeaderValue::from_static("application/json"));

        let out = custody.sequester(&req_headers, "openrouter");
        assert_eq!(out.hop_id, "hop-1");
        assert_eq!(
            out.headers.get("authorization").unwrap(),
            "Bearer agent-shim-sequestered"
        );
        assert_eq!(
            out.headers.get("x-api-key").unwrap(),
            SEQUESTERED_CREDENTIAL
        );
        assert_eq!(out.headers.get("content-type").unwrap(), "application/json");

        // Wrong provider refuses
        assert_eq!(custody.redeem("hop-1", "zai"), None);

        // Multiple retries within the same hop redeem identically
        let creds = custody.redeem("hop-1", "openrouter").unwrap();
        let mut hop_back = out.headers;
        hop_back.insert("authorization", HeaderValue::from_static("Bearer forged"));
        let restored = restore_credentials(&hop_back, &creds);
        assert_eq!(restored.get("authorization").unwrap(), "Bearer real-jwt");
        assert_eq!(restored.get("x-api-key").unwrap(), "sk-real-key");

        // Release invalidates hop_id idempotently
        custody.release("hop-1");
        custody.release("hop-1");
        assert_eq!(custody.redeem("hop-1", "openrouter"), None);
    }
}
