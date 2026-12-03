//! How much memory a machine uses, read from what the operating system prints.

use crate::numbers::to_fixed;

const BYTES_PER_KIBIBYTE: f64 = 1024.0;
const SMALLER_UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
const LARGEST_UNIT: &str = "TB";
const FIRST_WHOLE_DIGITS: f64 = 10.0;

/// How much of the machine's memory is in use, in bytes.
#[derive(Debug, PartialEq)]
pub struct MemoryUse {
    pub used_bytes: f64,
    pub total_bytes: f64,
}

/// A byte count in the largest unit that keeps it at or above one, with one decimal place below ten units and none from ten up (`512 MB`, `7.6 GB`, `16 GB`).
pub fn format_bytes(bytes: f64) -> String {
    let mut value = bytes.max(0.0);
    for unit in SMALLER_UNITS {
        if value < BYTES_PER_KIBIBYTE {
            return format!(
                "{} {unit}",
                to_fixed(
                    value,
                    if value >= FIRST_WHOLE_DIGITS || unit == "B" {
                        0
                    } else {
                        1
                    }
                )
            );
        }
        value /= BYTES_PER_KIBIBYTE;
    }
    format!(
        "{} {LARGEST_UNIT}",
        to_fixed(value, if value >= FIRST_WHOLE_DIGITS { 0 } else { 1 })
    )
}

/// Whether `ch` is what a regular expression's `\s` matches.
fn is_space(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

/// Every place in `text` where `label` is followed, after at least one space when `spaced`, by digits: each as the number and the text after it. With `line_start` the label must begin a line.
fn numbers_after<'a>(
    text: &'a str,
    label: &str,
    spaced: bool,
    line_start: bool,
) -> Vec<(f64, &'a str)> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find(label) {
        let start = from + offset;
        from = start + label.len();
        if line_start && start > 0 && !text[..start].ends_with('\n') {
            continue;
        }
        let mut rest = &text[from..];
        if spaced {
            let trimmed = rest.trim_start_matches(is_space);
            if trimmed.len() == rest.len() {
                continue;
            }
            rest = trimmed;
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0
            && let Ok(number) = rest[..digits].parse()
        {
            found.push((number, &rest[digits..]));
        }
    }
    found
}

/// The first number after `label` (see `numbers_after`) whose following text `accepts`.
fn first_number(
    text: &str,
    label: &str,
    spaced: bool,
    line_start: bool,
    accepts: impl Fn(&str) -> bool,
) -> Option<f64> {
    numbers_after(text, label, spaced, line_start)
        .into_iter()
        .find(|(_, after)| accepts(after))
        .map(|(number, _)| number)
}

/// Whether `after` begins with at least one space and then `unit`.
fn after_spaces_is(after: &str, unit: &str) -> bool {
    let trimmed = after.trim_start_matches(is_space);
    trimmed.len() != after.len() && trimmed.starts_with(unit)
}

/// The bytes in use on macOS, from `vm_stat`'s page counts: active and wired pages and the pages the compressor occupies. `None` when the output lacks any of the four figures.
pub fn used_bytes_from_vm_stat(output: &str) -> Option<f64> {
    let page_size = first_number(output, "page size of ", false, false, |after| {
        after.starts_with(" bytes")
    })?;
    let active = first_number(output, "Pages active:", true, false, |_| true)?;
    let wired = first_number(output, "Pages wired down:", true, false, |_| true)?;
    let compressed = first_number(output, "Pages occupied by compressor:", true, false, |_| {
        true
    })?;
    Some((active + wired + compressed) * page_size)
}

/// The memory use on Linux, from `/proc/meminfo`: what the kernel reports as not available is in use. `None` when the text lacks either figure.
pub fn memory_use_from_meminfo(text: &str) -> Option<MemoryUse> {
    let total_kibibytes = first_number(text, "MemTotal:", true, true, |after| {
        after_spaces_is(after, "kB")
    })?;
    let available_kibibytes = first_number(text, "MemAvailable:", true, true, |after| {
        after_spaces_is(after, "kB")
    })?;
    let total_bytes = total_kibibytes * BYTES_PER_KIBIBYTE;
    Some(MemoryUse {
        total_bytes,
        used_bytes: total_bytes - available_kibibytes * BYTES_PER_KIBIBYTE,
    })
}
