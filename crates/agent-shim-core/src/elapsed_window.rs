//! Whether a window of time has passed since a stamp, with a clock that may step backwards.

/// Whether `now_ms` is within `window_ms` after `since_ms`: the time since a stamp, bounded on both sides, so a clock that has stepped backwards since the stamp never reads as within.
pub fn within(since_ms: f64, now_ms: f64, window_ms: f64) -> bool {
    let age = now_ms - since_ms;
    age >= 0.0 && age < window_ms
}

/// For a window that holds something back (a backoff, an allowance, a log interval): whether `now_ms` is within `window_ms` after `since_ms`, and the stamp to keep. A clock that has stepped backwards moves the stamp back with it, so the hold lifts after one whole window, never after the whole of the time the clock lost.
pub fn hold_from(since_ms: f64, now_ms: f64, window_ms: f64) -> (bool, f64) {
    let since = since_ms.min(now_ms);
    (now_ms - since < window_ms, since)
}
