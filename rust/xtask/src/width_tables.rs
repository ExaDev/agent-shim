//! `width-tables`: writes `agent-shim-core/src/unicode_tables.rs`, the Unicode data the display width is computed from, out of the Unicode data files; `--check` compares instead. The files are downloaded once into the workspace's build directory and held to the digests here, so the tables follow from the Unicode version and nothing else. `--ucd <directory>` reads them from a directory instead.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::TaskError;
use crate::sha256::hex_digest;

const VERSION: &str = "17.0.0";

/// Each data file: its path under `https://www.unicode.org/Public/<version>/` and the SHA-256 of its bytes.
const FILES: [(&str, &str); 6] = [
    (
        "ucd/extracted/DerivedGeneralCategory.txt",
        "d62e5bab70ca74f099343f71224fa051cb1fdd61a1ab45c0488c44cfc0b6102e",
    ),
    (
        "ucd/DerivedCoreProperties.txt",
        "24c7fed1195c482faaefd5c1e7eb821c5ee1fb6de07ecdbaa64b56a99da22c08",
    ),
    (
        "ucd/emoji/emoji-data.txt",
        "2cb2bb9455cda83e8481541ecf5b6dfda66a3bb89efa3fa7c5297eccf607b72b",
    ),
    (
        "ucd/EastAsianWidth.txt",
        "ea7ce50f3444a050333448dffef1cadd9325af55cbb764b4a2280faf52170a33",
    ),
    (
        "emoji/emoji-sequences.txt",
        "12cc8267dc33cbd11ed32bcf6fc5dc2ad9c7a77bae1bdfba2f41b1b9b3ead8dd",
    ),
    (
        "emoji/emoji-zwj-sequences.txt",
        "5b25441daed2322b068c5e70cda522946a4f0274df864445a1965a92e5fc5cad",
    ),
];

/// The contents of the data files, in the order of [`FILES`].
struct Data {
    categories: String,
    properties: String,
    emoji: String,
    widths: String,
    sequences: String,
    zwj_sequences: String,
}

const FIRST_SURROGATE: u32 = 0xd800;
const LAST_SURROGATE: u32 = 0xdfff;
const MAX_CODE_POINT: u32 = 0x10_ffff;

/// A data line's fields, its comment left out.
fn fields(line: &str) -> Option<(&str, &str)> {
    let line = line.split('#').next().unwrap_or_default();
    let (first, rest) = line.split_once(';')?;
    Some((
        first.trim(),
        rest.split(';').next().unwrap_or_default().trim(),
    ))
}

/// `XXXX` or `XXXX..YYYY`.
fn range(text: &str) -> Option<(u32, u32)> {
    let hex = |part: &str| u32::from_str_radix(part, 16).ok();
    match text.split_once("..") {
        Some((low, high)) => Some((hex(low)?, hex(high)?)),
        None => hex(text).map(|point| (point, point)),
    }
}

/// The code points the file gives one of the values.
fn having(file: &str, values: &[&str]) -> BTreeSet<u32> {
    file.lines()
        .filter_map(fields)
        .filter(|(_, value)| values.contains(value))
        .filter_map(|(points, _)| range(points))
        .flat_map(|(low, high)| low..=high)
        .collect()
}

/// The code points East Asian Width makes wide or fullwidth. The `@missing` lines give unassigned ranges a width the data lines then override.
fn wide(file: &str) -> BTreeSet<u32> {
    let mut wide = vec![false; MAX_CODE_POINT as usize + 1];
    let mut apply = |points: &str, value: &str| {
        if let Some((low, high)) = range(points) {
            let value = matches!(value, "W" | "F" | "Wide" | "Fullwidth");
            for point in low..=high.min(MAX_CODE_POINT) {
                wide[point as usize] = value;
            }
        }
    };
    for line in file.lines() {
        if let Some(missing) = line.strip_prefix("# @missing:")
            && let Some((points, value)) = missing.split_once(';')
        {
            apply(points.trim(), value.trim());
        }
    }
    for (points, value) in file.lines().filter_map(fields) {
        apply(points, value);
    }
    (0..=MAX_CODE_POINT)
        .filter(|&point| wide[point as usize])
        .collect()
}

/// The points as inclusive ranges. Surrogates are not scalar values, so no range holds one.
fn ranges(points: &BTreeSet<u32>) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for &point in points {
        if (FIRST_SURROGATE..=LAST_SURROGATE).contains(&point) {
            continue;
        }
        match ranges.last_mut() {
            Some((_, high)) if *high + 1 == point => *high = point,
            _ => ranges.push((point, point)),
        }
    }
    ranges
}

/// Every emoji sequence of the two sequence files: a range is one sequence a code point, a list is one sequence.
fn sequences(files: [&str; 2]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (points, _) in files
        .iter()
        .flat_map(|file| file.lines().filter_map(fields))
    {
        if points.contains("..") {
            if let Some((low, high)) = range(points) {
                found.extend((low..=high).filter_map(char::from_u32).map(String::from));
            }
            continue;
        }
        let sequence: Option<String> = points
            .split_whitespace()
            .map(|point| u32::from_str_radix(point, 16).ok().and_then(char::from_u32))
            .collect();
        found.extend(sequence.filter(|sequence| !sequence.is_empty()));
    }
    found
}

/// The source file, with `header` as its first line.
fn body(header: &str, data: &Data) -> String {
    let category = |values: &[&str]| having(&data.categories, values);
    let mut invisible = category(&["Cc", "Cf", "Mn", "Me"]);
    invisible.extend(having(&data.properties, &["Default_Ignorable_Code_Point"]));
    let tables: [(&str, BTreeSet<u32>, &str); 7] = [
        (
            "INVISIBLE",
            invisible,
            "Code points string-width gives no cell: Default_Ignorable_Code_Point, Control, Format, Nonspacing_Mark and Enclosing_Mark.",
        ),
        (
            "SPACING_MARK",
            category(&["Mc"]),
            "Code points with the general category Spacing_Mark.",
        ),
        (
            "EXTENDED_PICTOGRAPHIC",
            having(&data.emoji, &["Extended_Pictographic"]),
            "Code points with the Extended_Pictographic property.",
        ),
        (
            "SPACE_SEPARATOR",
            category(&["Zs"]),
            "Code points with the general category Space_Separator.",
        ),
        (
            "FORMAT",
            category(&["Cf"]),
            "Code points with the general category Format.",
        ),
        (
            "CONTROL_OR_SEPARATOR",
            category(&["Cc", "Cf", "Cs", "Co", "Cn", "Zs", "Zl", "Zp"]),
            "Code points in the general categories Other (control, format, private use, unassigned) and Separator.",
        ),
        (
            "WIDE",
            wide(&data.widths),
            "Code points that get-east-asian-width gives two columns, with ambiguous characters narrow.",
        ),
    ];
    let mut body = format!("{header}\n\n");
    for (name, points, document) in tables {
        let entries: Vec<String> = ranges(&points)
            .iter()
            .map(|(low, high)| format!("(0x{low:X}, 0x{high:X})"))
            .collect();
        let _ = write!(
            body,
            "/// {document}\npub static {name}: &[(u32, u32)] = &[{}];\n\n",
            entries.join(", ")
        );
    }
    let emoji: Vec<String> = sequences([&data.sequences, &data.zwj_sequences])
        .iter()
        .map(|sequence| {
            let escaped: String = sequence
                .chars()
                .map(|c| format!("\\u{{{:x}}}", u32::from(c)))
                .collect();
            format!("\"{escaped}\"")
        })
        .collect();
    let _ = write!(
        body,
        "/// Every sequence of the RGI_Emoji property that the emoji-regex package lists, sorted by bytes so a lookup is a binary search.\npub static RGI_EMOJI: &[&str] = &[{}];\n",
        emoji.join(", ")
    );
    body
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> TaskError {
    let path = path.to_path_buf();
    move |source| TaskError::Io { path, source }
}

/// The bytes of the file as `directory` holds it, or None when it does not, held to the digest either way.
fn verified(path: &Path, digest: &str) -> Result<Option<String>, TaskError> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(path).map_err(io(path))?;
    if hex_digest(&bytes) != digest {
        return Err(TaskError::Build(format!(
            "{} is not the Unicode {VERSION} file: remove it to download it again",
            path.display()
        )));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| TaskError::Build(format!("{} is not UTF-8", path.display())))
}

fn download(url: &str, path: &Path) -> Result<(), TaskError> {
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "5", "--retry-all-errors", "-o"])
        .arg(path)
        .arg(url)
        .status()
        .map_err(io(Path::new("curl")))?;
    if status.success() {
        Ok(())
    } else {
        Err(TaskError::Build(format!("could not download {url}")))
    }
}

fn data(given: Option<&Path>) -> Result<Data, TaskError> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = workspace.parent().unwrap_or(workspace);
    let directory = given.map_or_else(
        || workspace.join("target/ucd").join(VERSION),
        Path::to_path_buf,
    );
    let mut contents = Vec::new();
    for (remote, digest) in FILES {
        let name = remote.rsplit('/').next().unwrap_or(remote);
        let path: PathBuf = directory.join(name);
        if verified(&path, digest)?.is_none() {
            if given.is_some() {
                return Err(TaskError::Build(format!(
                    "{} does not exist",
                    path.display()
                )));
            }
            std::fs::create_dir_all(&directory).map_err(io(&directory))?;
            download(
                &format!("https://www.unicode.org/Public/{VERSION}/{remote}"),
                &path,
            )?;
        }
        contents.push(
            verified(&path, digest)?
                .ok_or_else(|| TaskError::Build(format!("{} does not exist", path.display())))?,
        );
    }
    let mut contents = contents.into_iter();
    let mut next = || contents.next().unwrap_or_default();
    Ok(Data {
        categories: next(),
        properties: next(),
        emoji: next(),
        widths: next(),
        sequences: next(),
        zwj_sequences: next(),
    })
}

pub fn run(check: bool, ucd: Option<&Path>) -> Result<Vec<String>, TaskError> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = workspace
        .parent()
        .unwrap_or(workspace)
        .join("crates/agent-shim-core/src/unicode_tables.rs");
    let current = std::fs::read_to_string(&output).map_err(io(&output))?;
    // The first line says who wrote the file, and both generators write the same data under it.
    let header = current.lines().next().unwrap_or_default();
    let body = body(header, &data(ucd)?);
    if !check {
        std::fs::write(&output, body).map_err(io(&output))?;
        return Ok(Vec::new());
    }
    if body == current {
        return Ok(Vec::new());
    }
    let differing: Vec<&str> = body
        .lines()
        .zip(current.lines())
        .filter(|(written, held)| written != held)
        .filter_map(|(written, _)| written.split(':').next())
        .collect();
    Ok(vec![format!(
        "width-tables: {} differs from what the Unicode {VERSION} data gives ({})",
        output.display(),
        differing.join("; ")
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_join_into_ranges_without_surrogates() {
        let file = "0041..0043 ; X # c\n0044 ; X\nD7FF..E000 ; X\n0050 ; Y\n";
        assert_eq!(
            ranges(&having(file, &["X"])),
            [(0x41, 0x44), (0xD7FF, 0xD7FF), (0xE000, 0xE000)]
        );
    }

    #[test]
    fn a_data_line_overrides_the_width_of_a_missing_range() {
        let file = "# @missing: 0000..10FFFF; N\n# @missing: 3400..3403; W\n3401 ; N\n3000 ; F\n0041 ; Na\n";
        assert_eq!(
            ranges(&wide(file)),
            [(0x3000, 0x3000), (0x3400, 0x3400), (0x3402, 0x3403)]
        );
    }

    #[test]
    fn a_range_is_one_sequence_a_point_and_a_list_is_one_sequence() {
        let found = sequences([
            "231A..231B ; Basic_Emoji ; x\n",
            "0023 FE0F 20E3 ; Emoji_Keycap_Sequence ; y\n",
        ]);
        assert_eq!(found.len(), 3);
        assert!(found.contains("#\u{fe0f}\u{20e3}"));
    }
}
