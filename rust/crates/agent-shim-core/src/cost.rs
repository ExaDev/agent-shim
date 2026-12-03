//! What a session costs and how an amount is written.

use std::collections::BTreeMap;

use crate::numbers::to_fixed;

const TOKENS_PER_MILLION: f64 = 1_000_000.0;

/// A cache write costs this multiple of the input price and a cache read this fraction of it: Anthropic's published prompt-caching ratios.
const CACHE_WRITE_PRICE_RATIO: f64 = 1.25;
const CACHE_READ_PRICE_RATIO: f64 = 0.1;

/// A model's prices in US dollars per million tokens.
#[derive(Clone, Copy, Debug)]
pub struct Price {
    pub input: f64,
    pub output: f64,
}

/// The tokens a request used.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub input_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
    pub cache_creation_input_tokens: Option<f64>,
    pub cache_read_input_tokens: Option<f64>,
}

/// What pricing a request reads of its usage record: the provider and model it names and the tokens it used.
#[derive(Clone, Debug)]
pub struct CostedRecord {
    pub provider: String,
    pub model: Option<String>,
    pub usage: Option<Usage>,
}

/// What the requests the door served for one session cost, priced from the configured per-model prices (keyed by `<provider>/<model>`), or `None` when there is nothing to state. A request whose model has no configured price makes the whole figure unknown, since a partial total would read as a whole one.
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

/// Amounts from a dollar up are written to the cent; below it they carry more places, so a session's first cents are not drawn as nothing.
const CENTS_FROM_USD: f64 = 1.0;
const MILLS_FROM_USD: f64 = 0.1;
const MILL_PLACES: usize = 3;
const FINE_PLACES: usize = 4;

/// A dollar amount as `$1.23`, `$0.123` or `$0.0123`.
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
