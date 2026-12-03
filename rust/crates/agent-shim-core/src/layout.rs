//! Laying the statusline's header segments and rows out in lines.

use std::collections::{HashMap, HashSet};

use crate::bar_grid::{BarCell, BarUnit, draw_inline, layout_bar_grid};
use crate::width::string_width;

/// What stands between the parts of a line: header segments, bars and the windows of a row drawn as text.
pub const SEPARATOR: &str = " | ";

/// A header segment drawn, with the name that says which it is.
pub struct HeaderPart {
    pub name: String,
    pub text: String,
}

/// The header segments as the units the layout packs: each segment alone, except that under `truncate` a vcs segment drawn straight after the project segment joins it with a space into one unit.
pub fn header_units(parts: &[HeaderPart], truncate: bool) -> Vec<String> {
    let mut units: Vec<String> = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let after_project = index > 0 && parts[index - 1].name == "project";
        match units.last_mut() {
            Some(last) if truncate && part.name == "vcs" && after_project => {
                last.push(' ');
                last.push_str(&part.text);
            }
            _ => units.push(part.text.clone()),
        }
    }
    units
}

/// Justifies texts across the line's width: the first flush left, the last flush right, and each separator sharing the spare space evenly around its pipe. A line with no spare width, or a single text, joins plainly.
fn justify(texts: &[String], max_width: usize, separator: &str) -> String {
    if texts.len() < 2 {
        return texts.join(separator);
    }
    let separator_length = string_width(separator);
    let total: usize = texts.iter().map(|text| string_width(text)).sum::<usize>()
        + separator_length * (texts.len() - 1);
    let Some(spare) = max_width.checked_sub(total).filter(|spare| *spare > 0) else {
        return texts.join(separator);
    };
    let gaps = texts.len() - 1;
    let extra_per_gap = spare / gaps;
    let mut remainder = spare % gaps;
    let mut out = String::new();
    for (index, text) in texts.iter().enumerate() {
        if index > 0 {
            let extra = extra_per_gap + usize::from(remainder > 0);
            remainder = remainder.saturating_sub(1);
            let left = extra / 2;
            out.push_str(&format!(
                "{}|{}",
                " ".repeat(left + 1),
                " ".repeat(extra - left + 1)
            ));
        }
        out.push_str(text);
    }
    out
}

/// Packs texts onto as few lines as fit, in order: a text joins the current line when it fits beside what is there with the separator between, and a text already alone on a line that is still too wide stays whole.
pub fn pack_lines(texts: &[String], max_width: usize, separator: &str) -> Vec<Vec<String>> {
    let separator_length = string_width(separator);
    let mut lines: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut current_width = 0;
    for text in texts {
        let width = string_width(text);
        let added = if current.is_empty() {
            width
        } else {
            width + separator_length
        };
        if !current.is_empty() && current_width + added > max_width {
            lines.push(std::mem::replace(&mut current, vec![text.clone()]));
            current_width = width;
        } else {
            current.push(text.clone());
            current_width += added;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Packs texts onto as few lines as fit (see `pack_lines`), each line justified across the width.
pub fn layout_header(texts: &[String], max_width: usize, separator: &str) -> String {
    pack_lines(texts, max_width, separator)
        .iter()
        .map(|line| justify(line, max_width, separator))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a row drew: bars, which are laid out on a grid with the bars beside them, or lines of text, which are drawn as they are.
pub enum RowOutput {
    Bars(Vec<BarCell>),
    Lines(Vec<String>),
}

/// A row as it was drawn, with the name that says which it is.
pub struct DrawnRow {
    pub name: String,
    pub output: RowOutput,
}

/// The settings that decide how rows are laid out: whether neighbouring bar rows share a line, the groups of rows that may share a line, and the rows that start a right-aligned part of one.
pub struct RowsLayoutSettings {
    pub merge_bars: bool,
    pub merge: Vec<Vec<String>>,
    pub right_align: Vec<String>,
    pub bar_cells: usize,
}

enum Item<'a> {
    Bars(BarUnit<'a>),
    Lines(Vec<String>),
}

fn is_empty(output: &RowOutput) -> bool {
    match output {
        RowOutput::Bars(cells) => cells.is_empty(),
        RowOutput::Lines(lines) => lines.is_empty(),
    }
}

/// A row on one line, or `None` when it needs more: bars at their base size with the separator between them, or a row of text that is a single line.
fn one_line_of(output: &RowOutput, bar_cells: usize) -> Option<String> {
    match output {
        RowOutput::Bars(cells) => Some(draw_inline(cells, SEPARATOR, bar_cells)),
        RowOutput::Lines(lines) if lines.len() == 1 => lines.first().cloned(),
        RowOutput::Lines(_) => None,
    }
}

/// Splits rows already known to fit on one line, joined, into a left part and a right part and pads the gap between them with spaces, the right part beginning at the first row named in `right_align`.
fn align_right(
    lines: &[(&str, String)],
    right_align: &HashSet<&str>,
    width: usize,
) -> Option<String> {
    let split = lines
        .iter()
        .position(|(name, _)| right_align.contains(name))
        .filter(|split| *split >= 1)?;
    let join = |part: &[(&str, String)]| {
        part.iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join(SEPARATOR)
    };
    let (left, right) = (join(&lines[..split]), join(&lines[split..]));
    Some(format!(
        "{left}{}{right}",
        " ".repeat(width.saturating_sub(string_width(&left) + string_width(&right)))
    ))
}

fn item_of(row: &DrawnRow) -> Item<'_> {
    match &row.output {
        RowOutput::Bars(cells) => Item::Bars(vec![cells.as_slice()]),
        RowOutput::Lines(lines) => Item::Lines(lines.clone()),
    }
}

/// The items a sequence of rows from one merge group lays out as: one item when the rows fit on a single line together, else each row as its own item.
fn merged_items<'a>(
    rows: &[&'a DrawnRow],
    settings: &RowsLayoutSettings,
    width: usize,
) -> Vec<Item<'a>> {
    let right_align: HashSet<&str> = settings.right_align.iter().map(String::as_str).collect();
    let aligned = rows
        .iter()
        .enumerate()
        .any(|(index, row)| index > 0 && right_align.contains(row.name.as_str()));
    if !aligned
        && rows
            .iter()
            .all(|row| matches!(row.output, RowOutput::Bars(_)))
    {
        // Bars alone share a grid, which fills the line and falls back to rows of their own when the line is too narrow.
        let unit: BarUnit<'a> = rows
            .iter()
            .filter_map(|row| {
                if let RowOutput::Bars(cells) = &row.output {
                    Some(cells.as_slice())
                } else {
                    None
                }
            })
            .collect();
        return vec![Item::Bars(unit)];
    }
    let lines: Vec<(&str, Option<String>)> = rows
        .iter()
        .map(|row| {
            (
                row.name.as_str(),
                one_line_of(&row.output, settings.bar_cells),
            )
        })
        .collect();
    let texts: Vec<(&str, String)> = lines
        .into_iter()
        .filter_map(|(name, text)| text.map(|text| (name, text)))
        .collect();
    if texts.len() == rows.len() {
        let joined = texts
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join(SEPARATOR);
        if string_width(&joined) <= width {
            return vec![Item::Lines(vec![
                align_right(&texts, &right_align, width).unwrap_or(joined),
            ])];
        }
    }
    rows.iter().map(|row| item_of(row)).collect()
}

/// The run key of the bar rows that are in no group while `merge_bars` is set: they share a run with each other, but never with a group's rows.
const BARS_RUN: i64 = -1;

/// The rows cut into runs of rows that sit next to each other and share a run key: the index of their merge group, or the bars run for bar rows outside every group when `merge_bars` is set. Any other row is a run of its own. A run of bar rows with nothing to show is left out.
fn runs_of<'a>(rows: &'a [DrawnRow], settings: &RowsLayoutSettings) -> Vec<Vec<&'a DrawnRow>> {
    let mut group_of: HashMap<&str, i64> = HashMap::new();
    for (index, group) in settings.merge.iter().enumerate() {
        for name in group {
            group_of.insert(name.as_str(), index as i64);
        }
    }
    let key_of = |row: &DrawnRow| {
        group_of.get(row.name.as_str()).copied().or_else(|| {
            (settings.merge_bars && matches!(row.output, RowOutput::Bars(_))).then_some(BARS_RUN)
        })
    };
    let mut runs: Vec<(Option<i64>, Vec<&DrawnRow>)> = Vec::new();
    for row in rows {
        let key = key_of(row);
        match runs.last_mut() {
            Some(last) if key.is_some() && last.0 == key => last.1.push(row),
            _ => runs.push((key, vec![row])),
        }
    }
    let silent = |run: &(Option<i64>, Vec<&DrawnRow>)| {
        run.1
            .iter()
            .all(|row| matches!(row.output, RowOutput::Bars(_)) && is_empty(&row.output))
    };
    let mut kept: Vec<(Option<i64>, Vec<&DrawnRow>)> = Vec::new();
    for run in runs.into_iter().filter(|candidate| !silent(candidate)) {
        match kept.last_mut() {
            Some(last) if run.0 == Some(BARS_RUN) && last.0 == Some(BARS_RUN) => {
                last.1.extend(run.1)
            }
            _ => kept.push(run),
        }
    }
    kept.into_iter().map(|run| run.1).collect()
}

/// The lines of the rows below the header. Rows that sit next to each other in the order and belong to one merge group, and bar rows outside every group while `merge_bars` is set, are joined onto a line when they fit together; the rest keep to lines of their own.
pub fn layout_rows(rows: &[DrawnRow], settings: &RowsLayoutSettings, width: usize) -> Vec<String> {
    let mut items: Vec<Item<'_>> = Vec::new();
    for run in runs_of(rows, settings) {
        let present: Vec<&DrawnRow> = run
            .into_iter()
            .filter(|row| !is_empty(&row.output))
            .collect();
        match present.len() {
            // A row of text, or a merge group with one, that has nothing to show still ends a run of bars.
            0 => items.push(Item::Lines(Vec::new())),
            1 => items.extend(present.iter().map(|row| item_of(row))),
            _ => items.extend(merged_items(&present, settings, width)),
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut units: Vec<BarUnit<'_>> = Vec::new();
    for item in items {
        match item {
            Item::Bars(unit) => units.push(unit),
            Item::Lines(own) => {
                lines.extend(layout_bar_grid(
                    &std::mem::take(&mut units),
                    width,
                    SEPARATOR,
                    settings.bar_cells,
                ));
                lines.extend(own);
            }
        }
    }
    lines.extend(layout_bar_grid(
        &units,
        width,
        SEPARATOR,
        settings.bar_cells,
    ));
    lines
}

/// What the rows contribute to the compact layout, in order: each bar at its base size, and each line of text, as units of one line apiece.
pub fn compact_units(rows: &[DrawnRow], bar_cells: usize) -> Vec<String> {
    rows.iter()
        .flat_map(|row| match &row.output {
            RowOutput::Bars(cells) => cells
                .iter()
                .map(|cell| draw_inline(std::slice::from_ref(cell), SEPARATOR, bar_cells))
                .collect(),
            RowOutput::Lines(lines) => lines.clone(),
        })
        .collect()
}
