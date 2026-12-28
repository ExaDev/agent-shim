//! The output speed of a session, measured between two refreshes of the statusline.

use serde_json::{Value, json};

use crate::cache_file::{cache_file_for, load_cache, save_cache};
use crate::json_read::{number, optional, required, strict};
use crate::ports::Ports;

/// How long apart two samples can be and still give a speed; further apart, the earlier one is stale.
pub const SPEED_WINDOW_MS: f64 = 2_000.0;

/// How close two samples can be before the speed is left unmeasured, since a short gap makes it noisy.
pub const MIN_SPEED_GAP_MS: f64 = 500.0;

/// How many bytes of transcript a token is taken to be when the client reports no output token count.
pub const TRANSCRIPT_BYTES_PER_TOKEN: f64 = 4.0;

const MS_PER_SECOND: f64 = 1_000.0;

/// What a refresh observed of the output: the time, the output tokens of the latest request when the client reports them, and the transcript's size, which stands in for tokens when the client reports none.
#[derive(Clone, Copy, Debug)]
pub struct SpeedSample {
    pub at: f64,
    pub output_tokens: Option<f64>,
    pub transcript_bytes: Option<f64>,
}

/// The result of comparing two samples.
#[derive(Debug, PartialEq)]
pub struct Speed {
    pub tokens_per_second: Option<f64>,
    /// Whether this sample should replace the previous one.
    pub remember: bool,
}

#[derive(Clone, Copy)]
enum Basis {
    OutputTokens,
    TranscriptBytes,
}

fn tokens_of(sample: SpeedSample, basis: Basis) -> Option<f64> {
    match basis {
        Basis::OutputTokens => sample.output_tokens,
        Basis::TranscriptBytes => sample
            .transcript_bytes
            .map(|bytes| bytes / TRANSCRIPT_BYTES_PER_TOKEN),
    }
}

/// The output speed in tokens a second between the previous sample and this one, and whether this sample should replace the previous. The basis is the current sample's: counted tokens when it has them, else the transcript's growth.
pub fn speed_between(previous: Option<SpeedSample>, current: SpeedSample) -> Speed {
    let basis = if current.output_tokens.is_none() {
        Basis::TranscriptBytes
    } else {
        Basis::OutputTokens
    };
    let Some(now) = tokens_of(current, basis) else {
        return Speed {
            tokens_per_second: None,
            remember: false,
        };
    };
    let Some((previous, before)) =
        previous.and_then(|sample| tokens_of(sample, basis).map(|tokens| (sample, tokens)))
    else {
        return Speed {
            tokens_per_second: None,
            remember: true,
        };
    };
    if now < before {
        return Speed {
            tokens_per_second: None,
            remember: true,
        };
    }
    let gap_ms = current.at - previous.at;
    if gap_ms > SPEED_WINDOW_MS || now == before {
        return Speed {
            tokens_per_second: None,
            remember: true,
        };
    }
    if gap_ms < MIN_SPEED_GAP_MS {
        return Speed {
            tokens_per_second: None,
            remember: false,
        };
    }
    Speed {
        tokens_per_second: Some((now - before) / (gap_ms / MS_PER_SECOND)),
        remember: true,
    }
}

/// The kind of cache file the sample kept between refreshes is in.
const CACHE_KIND: &str = "speed";

fn read_sample(value: &Value) -> Option<SpeedSample> {
    let map = strict(value, &["at", "outputTokens", "transcriptBytes"])?;
    Some(SpeedSample {
        at: required(map, "at", number)?,
        output_tokens: optional(map, "outputTokens", number)?,
        transcript_bytes: optional(map, "transcriptBytes", number)?,
    })
}

fn sample_json(sample: SpeedSample) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("at".to_owned(), json!(sample.at));
    if let Some(tokens) = sample.output_tokens {
        map.insert("outputTokens".to_owned(), json!(tokens));
    }
    if let Some(bytes) = sample.transcript_bytes {
        map.insert("transcriptBytes".to_owned(), json!(bytes));
    }
    Value::Object(map)
}

/// The output speed now, measured against the sample the previous refresh of this transcript's session kept, which this refresh replaces when the measure says to.
pub fn track_speed(ports: &dyn Ports, transcript_key: &str, current: SpeedSample) -> Option<f64> {
    let file = cache_file_for(ports, CACHE_KIND, transcript_key);
    let speed = speed_between(load_cache(ports, &file, read_sample), current);
    if speed.remember {
        save_cache(ports, &file, &sample_json(current), current.at);
    }
    speed.tokens_per_second
}
