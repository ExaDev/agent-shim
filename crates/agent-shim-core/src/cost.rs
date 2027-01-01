//! What a session costs and how an amount is written.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use crate::config_store::ConfigFs;
use crate::iso_time::parse_iso_ms;
use crate::numbers::to_fixed;
use crate::ports::Ports;
use crate::usage::store::{read_usage_log, segment_day};
use crate::usage_store::client_session_records_since;

const TOKENS_PER_MILLION: f64 = 1_000_000.0;

/// A cache write costs this multiple of the input price and a cache read this fraction of it: Anthropic's published prompt-caching ratios.
const CACHE_WRITE_PRICE_RATIO: f64 = 1.25;
const CACHE_READ_PRICE_RATIO: f64 = 0.1;

/// A model's prices in US dollars per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
}

/// The tokens a request used.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
    pub cache_creation_input_tokens: Option<f64>,
    pub cache_read_input_tokens: Option<f64>,
}

/// What pricing a request reads of its usage record: the provider and model it names and the tokens it used.
#[derive(Clone, Debug, PartialEq)]
pub struct CostedRecord {
    pub provider: String,
    pub model: Option<String>,
    pub usage: Option<Usage>,
}

/// Extracts `models.prices` from a validated/raw `models` config block into a lookup map.
#[must_use]
pub fn prices_from_models_config(models: &Value) -> BTreeMap<String, Price> {
    let mut out = BTreeMap::new();
    let Some(prices) = models.get("prices").and_then(Value::as_object) else {
        return out;
    };
    for (reference, entry) in prices {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if let (Some(input), Some(output)) = (
            obj.get("input")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite()),
            obj.get("output")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite()),
        ) {
            out.insert(reference.clone(), Price { input, output });
        }
    }
    out
}

/// What the requests the door served for one session cost, priced from the configured per-model prices (keyed by `<provider>/<model>`), or `None` when there is nothing to state. A request whose model has no configured price makes the whole figure unknown, since a partial total would read as a whole one.
#[must_use]
pub fn door_cost_usd_of(records: &[CostedRecord], prices: &BTreeMap<String, Price>) -> Option<f64> {
    let mut total = 0.0;
    let mut costed = 0usize;
    for record in records {
        let Some(usage) = record.usage else {
            continue;
        };
        let price = record
            .model
            .as_ref()
            .and_then(|model| prices.get(&format!("{}/{model}", record.provider)))?;
        let input_usd = (usage.input_tokens.unwrap_or(0.0)
            + usage.cache_creation_input_tokens.unwrap_or(0.0) * CACHE_WRITE_PRICE_RATIO
            + usage.cache_read_input_tokens.unwrap_or(0.0) * CACHE_READ_PRICE_RATIO)
            * price.input;
        total +=
            (input_usd + usage.output_tokens.unwrap_or(0.0) * price.output) / TOKENS_PER_MILLION;
        costed += 1;
    }
    (costed > 0).then_some(total)
}

fn door_cost_since_ms(now_ms: f64, session_duration_ms: Option<f64>) -> Option<f64> {
    let duration = session_duration_ms.filter(|d| d.is_finite())?;
    let start_day = segment_day(now_ms - duration);
    parse_iso_ms(&format!("{start_day}T00:00:00.000Z"))
}

/// Reads door session cost for `conversation_id` over [`ConfigFs`] (matching `readDoorCostUsd`).
#[must_use]
pub fn read_door_cost_usd_from_fs(
    fs: &dyn ConfigFs,
    log_dir: &Path,
    prices: &BTreeMap<String, Price>,
    conversation_id: &str,
    now_ms: f64,
    session_duration_ms: Option<f64>,
) -> Option<f64> {
    let since_ms = door_cost_since_ms(now_ms, session_duration_ms);
    let log = read_usage_log(fs, log_dir, since_ms).ok()?;
    #[allow(clippy::cast_precision_loss)]
    let opt_f64 = |v: Option<u64>| v.map(|n| n as f64);
    let costed: Vec<CostedRecord> = log
        .records
        .into_iter()
        .filter(|r| r.client_session_id.as_deref() == Some(conversation_id))
        .map(|r| CostedRecord {
            provider: r.provider,
            model: r.model,
            usage: r.usage.map(|u| Usage {
                input_tokens: opt_f64(u.input_tokens),
                output_tokens: opt_f64(u.output_tokens),
                cache_creation_input_tokens: opt_f64(u.cache_creation_input_tokens),
                cache_read_input_tokens: opt_f64(u.cache_read_input_tokens),
            }),
        })
        .collect();
    door_cost_usd_of(&costed, prices)
}

/// Reads door session cost for `conversation_id` over statusline [`Ports`].
#[must_use]
pub fn read_door_cost_usd_from_ports(
    ports: &dyn Ports,
    log_dir: &str,
    prices: &BTreeMap<String, Price>,
    conversation_id: &str,
    now_ms: f64,
    session_duration_ms: Option<f64>,
) -> Option<f64> {
    let since_ms = door_cost_since_ms(now_ms, session_duration_ms);
    let records = client_session_records_since(ports, log_dir, since_ms, conversation_id);
    let costed: Vec<CostedRecord> = records
        .into_iter()
        .filter_map(|record| {
            let provider = record.get("provider")?.as_str()?.to_owned();
            let model = record
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let usage = record
                .get("usage")
                .and_then(Value::as_object)
                .map(|u| Usage {
                    input_tokens: u.get("inputTokens").and_then(Value::as_f64),
                    output_tokens: u.get("outputTokens").and_then(Value::as_f64),
                    cache_creation_input_tokens: u
                        .get("cacheCreationInputTokens")
                        .and_then(Value::as_f64),
                    cache_read_input_tokens: u.get("cacheReadInputTokens").and_then(Value::as_f64),
                });
            Some(CostedRecord {
                provider,
                model,
                usage,
            })
        })
        .collect();
    door_cost_usd_of(&costed, prices)
}

/// Amounts from a dollar up are written to the cent; below it they carry more places, so a session's first cents are not drawn as nothing.
const CENTS_FROM_USD: f64 = 1.0;
const MILLS_FROM_USD: f64 = 0.1;
const MILL_PLACES: usize = 3;
const FINE_PLACES: usize = 4;

/// A dollar amount as `$1.23`, `$0.123` or `$0.0123`.
#[must_use]
pub fn format_usd(usd: f64) -> String {
    if usd >= CENTS_FROM_USD {
        return format!("${}", to_fixed(usd, 2));
    }
    if usd >= MILLS_FROM_USD {
        format!("${}", to_fixed(usd, MILL_PLACES))
    } else {
        format!("${}", to_fixed(usd, FINE_PLACES))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::json;

    use crate::config_store::{ConfigFs, MemoryConfigFs};
    use crate::ports::{EntryKind, FileRange};

    use super::*;

    struct MemPorts(RefCell<BTreeMap<String, String>>);

    impl Ports for MemPorts {
        fn run(&self, _: &str, _: &[&str], _: &str) -> Option<String> {
            None
        }
        fn run_in_file(&self, _: &str, _: &[&str], _: &str) -> Option<String> {
            None
        }
        fn home_directory(&self) -> String {
            "/home/u".to_owned()
        }
        fn entry_kind(&self, path: &str) -> Option<EntryKind> {
            if self.0.borrow().contains_key(path) {
                Some(EntryKind::File)
            } else {
                None
            }
        }
        fn real_path(&self, path: &str) -> Option<String> {
            Some(path.to_owned())
        }
        fn read_range(&self, _: &str, _: u64, _: u64) -> Option<FileRange> {
            None
        }
        fn read_text(&self, path: &str) -> Option<String> {
            self.0.borrow().get(path).cloned()
        }
        fn file_size(&self, _: &str) -> Option<u64> {
            None
        }
        fn list_directory(&self, dir: &str) -> Option<Vec<String>> {
            let prefix = format!("{}/", dir.trim_end_matches('/'));
            let names: Vec<String> = self
                .0
                .borrow()
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter(|rel| !rel.contains('/'))
                .map(str::to_owned)
                .collect();
            (!names.is_empty()).then_some(names)
        }
        fn write_text(&self, path: &str, text: &str) {
            self.0.borrow_mut().insert(path.to_owned(), text.to_owned());
        }
        fn remove_path(&self, path: &str) {
            self.0.borrow_mut().remove(path);
        }
        fn state_directory(&self) -> String {
            "/state".to_owned()
        }
        fn absolute_path(&self, path: &str) -> String {
            path.to_owned()
        }
        fn local_day(&self, _: f64) -> String {
            "2026-12-16".to_owned()
        }
        fn modified_at_ms(&self, _: &str) -> Option<f64> {
            None
        }
    }

    #[test]
    fn prices_from_models_and_door_cost_readers_agree() {
        let prices = prices_from_models_config(&json!({
            "prices": {
                "z/glm-4.7": { "input": 1.0, "output": 2.0 },
                "bad": "nope"
            }
        }));
        assert_eq!(prices.len(), 1);
        assert_eq!(
            prices.get("z/glm-4.7"),
            Some(&Price {
                input: 1.0,
                output: 2.0
            })
        );

        let rec1 = json!({
            "schemaVersion": 1,
            "at": "2026-12-16T10:00:00.000Z",
            "provider": "z",
            "clientSessionId": "conv-1",
            "route": "z",
            "method": "POST",
            "endpoint": "/v1/messages",
            "model": "glm-4.7",
            "status": 200,
            "latencyMs": 10,
            "durationMs": 50,
            "outcome": "completed",
            "usage": {
                "inputTokens": 500000,
                "outputTokens": 250000
            }
        });
        let rec_other = json!({
            "schemaVersion": 1,
            "at": "2026-12-16T10:01:00.000Z",
            "provider": "z",
            "clientSessionId": "conv-2",
            "route": "z",
            "method": "POST",
            "endpoint": "/v1/messages",
            "model": "unpriced",
            "status": 200,
            "latencyMs": 10,
            "durationMs": 50,
            "outcome": "completed",
            "usage": { "inputTokens": 100 }
        });
        let content = format!("{rec1}\n{rec_other}\n");

        let fs = MemoryConfigFs::new();
        fs.create_dir_all(Path::new("/log")).unwrap();
        fs.write_utf8(Path::new("/log/2026-12-16.1.jsonl"), &content)
            .unwrap();
        let now_ms = parse_iso_ms("2026-12-16T11:00:00.000Z").unwrap();
        let usd_fs = read_door_cost_usd_from_fs(
            &fs,
            Path::new("/log"),
            &prices,
            "conv-1",
            now_ms,
            Some(3_600_000.0),
        );
        assert!((usd_fs.unwrap() - 1.0).abs() < 1e-9);

        let mut map = BTreeMap::new();
        map.insert("/log/2026-12-16.1.jsonl".to_owned(), content);
        let ports = MemPorts(RefCell::new(map));
        let usd_ports = read_door_cost_usd_from_ports(
            &ports,
            "/log",
            &prices,
            "conv-1",
            now_ms,
            Some(3_600_000.0),
        );
        assert!((usd_ports.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(
            read_door_cost_usd_from_ports(&ports, "/log", &prices, "conv-2", now_ms, None),
            None
        );
    }
}
