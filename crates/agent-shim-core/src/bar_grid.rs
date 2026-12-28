//! Laying bars out in rows that share columns.

use crate::width::string_width;

/// The brackets a drawn bar wraps its cells in.
const BRACKET_COLUMNS: usize = 2;

/// One bar with the text around it: a label before it and the figures after it.
pub struct BarCell {
    pub prefix: String,
    pub suffix: String,
    /// Draws the bar, brackets included, with `cells` fill positions between the brackets.
    pub draw: Box<dyn Fn(usize) -> String>,
}

/// A run of related bars that starts a fresh row.
pub type BarGroup = [BarCell];

/// Groups that may share a row, drawn on one row when that fits and on rows of their own when it does not.
pub type BarUnit<'a> = Vec<&'a BarGroup>;

/// The measurements every row of a layout shares, one entry per column.
struct Grid<'a> {
    rows: Vec<Vec<&'a BarCell>>,
    columns: usize,
    /// The widest prefix of any cell that starts in the column.
    prefix_widths: Vec<usize>,
    /// The widest suffix of any cell that ends in the column.
    suffix_widths: Vec<usize>,
    /// The width of every row with each bar at its base size.
    base_width: usize,
}

/// The column a cell's bar ends in: a row's last cell runs on to the final column, so every row's last bar ends where every other row's does.
fn last_column_of(index: usize, row_length: usize, columns: usize) -> usize {
    if index == row_length - 1 {
        columns - 1
    } else {
        index
    }
}

fn measure_grid<'a>(
    rows: Vec<Vec<&'a BarCell>>,
    separator_length: usize,
    base_bar_cells: usize,
) -> Grid<'a> {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut prefix_widths = vec![0; columns];
    let mut suffix_widths = vec![0; columns];
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            let last = last_column_of(index, row.len(), columns);
            prefix_widths[index] = prefix_widths[index].max(string_width(&cell.prefix));
            suffix_widths[last] = suffix_widths[last].max(string_width(&cell.suffix));
        }
    }
    let fixed: usize = prefix_widths
        .iter()
        .chain(suffix_widths.iter())
        .sum::<usize>()
        + columns * (base_bar_cells + BRACKET_COLUMNS);
    let base_width = fixed + separator_length * columns.saturating_sub(1);
    Grid {
        rows,
        columns,
        prefix_widths,
        suffix_widths,
        base_width,
    }
}

fn pad_to(text: &str, width: usize) -> String {
    format!(
        "{text}{}",
        " ".repeat(width.saturating_sub(string_width(text)))
    )
}

/// `grid` drawn to `max_width`, one string a row.
fn render_grid(
    grid: &Grid<'_>,
    max_width: usize,
    separator: &str,
    base_bar_cells: usize,
) -> Vec<String> {
    let separator_length = string_width(separator);
    let spare = max_width.saturating_sub(grid.base_width);
    let bar_cells: Vec<usize> = (0..grid.columns)
        .map(|column| {
            base_bar_cells + spare / grid.columns + usize::from(column < spare % grid.columns)
        })
        .collect();
    let block_widths: Vec<usize> = bar_cells
        .iter()
        .map(|cells| cells + BRACKET_COLUMNS)
        .collect();
    grid.rows
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(index, cell)| {
                    let last = last_column_of(index, row.len(), grid.columns);
                    // A bar that runs on past its own column takes the space of every column it covers, up to where the final column's figures begin.
                    let mut block_width = block_widths[index];
                    for column in index + 1..=last {
                        block_width += separator_length
                            + grid.suffix_widths[column - 1]
                            + grid.prefix_widths[column]
                            + block_widths[column];
                    }
                    let prefix = pad_to(&cell.prefix, grid.prefix_widths[index]);
                    let bar = (cell.draw)(block_width - BRACKET_COLUMNS);
                    // A row's final cell carries no padding after its figures, since nothing follows to keep in line.
                    let suffix = if index == row.len() - 1 {
                        cell.suffix.clone()
                    } else {
                        pad_to(&cell.suffix, grid.suffix_widths[last])
                    };
                    format!("{prefix}{bar}{suffix}")
                })
                .collect::<Vec<_>>()
                .join(separator)
        })
        .collect()
}

/// A group of bars drawn at their base size on one line with the text around them, with `separator` between them, for a row that is joined to others on a single line.
pub fn draw_inline(group: &[BarCell], separator: &str, base_bar_cells: usize) -> String {
    group
        .iter()
        .map(|cell| {
            format!(
                "{}{}{}",
                cell.prefix,
                (cell.draw)(base_bar_cells),
                cell.suffix
            )
        })
        .collect::<Vec<_>>()
        .join(separator)
}

/// A group of bars as references, so a group can be laid out again on its own without copying a bar.
type Group<'a> = Vec<&'a BarCell>;

fn chunked_rows<'a>(group: &[&'a BarCell], size: usize) -> Vec<Vec<&'a BarCell>> {
    group.chunks(size).map(<[&BarCell]>::to_vec).collect()
}

fn layout<'a>(
    units: &[Vec<Group<'a>>],
    max_width: usize,
    separator: &str,
    base_bar_cells: usize,
) -> Vec<String> {
    let non_empty: Vec<Vec<&Group<'a>>> = units
        .iter()
        .map(|unit| {
            unit.iter()
                .filter(|group| !group.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|unit| !unit.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Vec::new();
    }
    let separator_length = string_width(separator);
    let groups: Vec<&Group<'a>> = non_empty.iter().flatten().copied().collect();
    let mut candidates: Vec<Grid<'a>> = vec![measure_grid(
        non_empty
            .iter()
            .map(|unit| {
                unit.iter()
                    .flat_map(|group| group.iter().copied())
                    .collect()
            })
            .collect(),
        separator_length,
        base_bar_cells,
    )];
    let chunked = |per_row: usize| {
        measure_grid(
            groups
                .iter()
                .flat_map(|group| chunked_rows(group, per_row))
                .collect(),
            separator_length,
            base_bar_cells,
        )
    };
    // One bar to a row pads every group's labels and figures to match, which a single unit's groups do not accept; units of their own are meant to line up, so they may.
    let fewest = if non_empty.len() > 1 { 1 } else { 2 };
    let most = groups.iter().map(|group| group.len()).max().unwrap_or(0);
    for per_row in (fewest..=most).rev() {
        candidates.push(chunked(per_row));
    }
    if let Some(fitting) = candidates.iter().find(|grid| grid.base_width <= max_width) {
        return render_grid(fitting, max_width, separator, base_bar_cells);
    }
    if groups.len() > 1 {
        return groups
            .iter()
            .flat_map(|group| {
                layout(
                    &[vec![(*group).clone()]],
                    max_width,
                    separator,
                    base_bar_cells,
                )
            })
            .collect();
    }
    let one_to_a_row = chunked(1);
    if one_to_a_row.base_width <= max_width {
        return render_grid(&one_to_a_row, max_width, separator, base_bar_cells);
    }
    one_to_a_row
        .rows
        .iter()
        .flat_map(|row| {
            render_grid(
                &measure_grid(vec![row.clone()], separator_length, base_bar_cells),
                max_width,
                separator,
                base_bar_cells,
            )
        })
        .collect()
}

/// Lays bars out in rows, sharing columns between rows as far as the layouts below allow. Each unit is a set of groups that may share a row, and the units are drawn one after another. The layout is the first of these that fits `max_width`: every unit on a row of its own in one shared grid; every group chunked into rows of at most the same number of bars, the most that fit, down to one bar to a row for several units; each group on its own; and a lone group one bar to a row, with each row aligned to itself when padding to match would not fit.
pub fn layout_bar_grid(
    units: &[BarUnit],
    max_width: usize,
    separator: &str,
    base_bar_cells: usize,
) -> Vec<String> {
    let by_reference: Vec<Vec<Group<'_>>> = units
        .iter()
        .map(|unit| unit.iter().map(|group| group.iter().collect()).collect())
        .collect();
    layout(&by_reference, max_width, separator, base_bar_cells)
}
