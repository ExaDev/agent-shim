//! The help text, formatted as commander formats it: usage, description, arguments, options and subcommands, with descriptions aligned and wrapped to the width of the output.

use crate::model::{Arg, Cmd, Opt, Takes};

/// The width commander wraps to when output is not a terminal.
pub const HELP_COLUMNS: usize = 80;

/// Descriptions in a column narrower than this are not wrapped.
const MIN_WIDTH_TO_WRAP: usize = 40;

/// The indent of every item in a list, and the space between a term and its description.
const ITEM_INDENT: usize = 2;
const SPACER_WIDTH: usize = 2;

/// What `RegExp`'s `\s` matches, which is not the same set as `char::is_whitespace`.
fn is_js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// The length of `text` in UTF-16 code units, which is what commander counts as the width of a term.
fn width(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text` split into lines no wider than `limit`, breaking only at whitespace, as commander's `boxWrap` does.
fn box_wrap(text: &str, limit: usize) -> String {
    if limit < MIN_WIDTH_TO_WRAP {
        return text.to_owned();
    }
    let mut wrapped: Vec<String> = Vec::new();
    for line in text.replace("\r\n", "\n").split('\n') {
        let chunks = chunks_of(line);
        let Some((first, rest)) = chunks.split_first() else {
            wrapped.push(String::new());
            continue;
        };
        let mut current = (*first).to_owned();
        let mut current_width = width(first);
        for chunk in rest {
            let chunk_width = width(chunk);
            if current_width + chunk_width <= limit {
                current.push_str(chunk);
                current_width += chunk_width;
                continue;
            }
            wrapped.push(current);
            let next = chunk.trim_start_matches(is_js_space);
            current = next.to_owned();
            current_width = width(next);
        }
        wrapped.push(current);
    }
    wrapped.join("\n")
}

/// The chunks `[\s]*[^\s]+` matches in `line`: each word with the whitespace before it.
fn chunks_of(line: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut in_word = false;
    for (index, ch) in line.char_indices() {
        if is_js_space(ch) {
            if in_word {
                chunks.push(&line[start..index]);
                start = index;
                in_word = false;
            }
        } else {
            in_word = true;
        }
    }
    if in_word {
        chunks.push(&line[start..]);
    }
    chunks
}

/// Whether `text` has a line that starts with whitespace, which the author laid out and wrapping would spoil.
fn preformatted(text: &str) -> bool {
    let mut after_newline = false;
    for ch in text.chars() {
        if after_newline && is_js_space(ch) && ch != '\r' && ch != '\n' {
            return true;
        }
        after_newline = ch == '\n';
    }
    false
}

/// The term and description of one list entry, aligned to `term_width` and wrapped to `help_width`.
fn format_item(term: &str, term_width: usize, description: &str, help_width: usize) -> String {
    let indent = " ".repeat(ITEM_INDENT);
    if description.is_empty() {
        return format!("{indent}{term}");
    }
    let padded = format!(
        "{term}{}",
        " ".repeat(term_width.saturating_sub(width(term)))
    );
    let remaining = help_width.saturating_sub(term_width + SPACER_WIDTH + ITEM_INDENT);
    let formatted = if remaining < MIN_WIDTH_TO_WRAP || preformatted(description) {
        description.to_owned()
    } else {
        box_wrap(description, remaining).replace(
            '\n',
            &format!("\n{}", " ".repeat(term_width + SPACER_WIDTH)),
        )
    };
    format!(
        "{indent}{padded}{}{}",
        " ".repeat(SPACER_WIDTH),
        formatted.replace('\n', &format!("\n{indent}"))
    )
}

/// How an argument is written in a usage line or a command's term: `<name>`, `[name]`, with `...` when variadic.
fn argument_name(arg: &Arg) -> String {
    let name = format!("{}{}", arg.name, if arg.variadic { "..." } else { "" });
    if arg.required {
        format!("<{name}>")
    } else {
        format!("[{name}]")
    }
}

/// The suffix commander adds to a description to show choices, a default and an environment variable.
fn extra_info(mut info: Vec<String>, description: &str) -> String {
    if info.is_empty() {
        return description.to_owned();
    }
    let extra = format!("({})", std::mem::take(&mut info).join(", "));
    if description.is_empty() {
        extra
    } else {
        format!("{description} {extra}")
    }
}

fn choices_info(choices: &[&str]) -> Option<String> {
    if choices.is_empty() {
        return None;
    }
    Some(format!(
        "choices: {}",
        choices
            .iter()
            .map(|choice| json_string(choice))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// `value` as a JSON string, the way `JSON.stringify` writes it.
fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn option_description(option: &Opt) -> String {
    let mut info = Vec::new();
    if let Some(choices) = choices_info(option.choices) {
        info.push(choices);
    }
    if let Some(default) = option.default_json {
        let boolean_default = default == "true" || default == "false";
        if option.takes != Takes::Nothing || (option.is_boolean() && boolean_default) {
            info.push(format!("default: {default}"));
        }
    }
    if let Some(preset) = option.preset_json
        && option.takes == Takes::Optional
    {
        info.push(format!("preset: {preset}"));
    }
    if let Some(env) = option.env {
        info.push(format!("env: {env}"));
    }
    extra_info(info, option.description)
}

fn argument_description(arg: &Arg) -> String {
    let mut info = Vec::new();
    if let Some(choices) = choices_info(arg.choices) {
        info.push(choices);
    }
    if let Some(default) = arg.default_json {
        info.push(format!("default: {default}"));
    }
    extra_info(info, arg.description)
}

/// The `-h, --help` option commander adds to every command that answers it.
static HELP_OPTION: Opt = Opt {
    flags: "-h, --help",
    long: Some("--help"),
    short: Some("-h"),
    description: "display help for command",
    takes: Takes::Nothing,
    negate: false,
    variadic: false,
    default_json: None,
    hidden: false,
    mandatory: false,
    env: None,
    choices: &[],
    preset_json: None,
    group: None,
    custom_parser: false,
};

/// The options of `cmd` that its help lists, including the help option itself.
pub fn visible_options(cmd: &Cmd) -> Vec<&Opt> {
    let mut options: Vec<&Opt> = cmd.options.iter().filter(|option| !option.hidden).collect();
    if cmd.help_option {
        let short_taken = cmd.find_option("-h").is_some();
        let long_taken = cmd.find_option("--help").is_some();
        if !short_taken && !long_taken {
            options.push(&HELP_OPTION);
        }
    }
    options
}

/// One row of the list of subcommands: a real command or the implicit `help [command]` command.
enum Row<'a> {
    Command(&'a Cmd),
    Help,
}

fn visible_commands(cmd: &Cmd) -> Vec<Row<'_>> {
    let mut rows: Vec<Row<'_>> = cmd
        .children
        .iter()
        .filter(|child| !child.hidden)
        .map(Row::Command)
        .collect();
    if cmd.help_command {
        rows.push(Row::Help);
    }
    rows
}

fn subcommand_term(row: &Row<'_>) -> String {
    match row {
        Row::Help => "help [command]".to_owned(),
        Row::Command(cmd) => {
            let args = cmd
                .args
                .iter()
                .map(argument_name)
                .collect::<Vec<_>>()
                .join(" ");
            let alias = cmd
                .aliases
                .first()
                .map_or(String::new(), |alias| format!("|{alias}"));
            format!(
                "{}{alias}{}{}",
                cmd.name,
                if cmd.options.is_empty() {
                    ""
                } else {
                    " [options]"
                },
                if args.is_empty() {
                    String::new()
                } else {
                    format!(" {args}")
                }
            )
        }
    }
}

fn subcommand_description(row: &Row<'_>) -> String {
    match row {
        Row::Help => "display help for command".to_owned(),
        Row::Command(cmd) => (if cmd.summary.is_empty() {
            cmd.description
        } else {
            cmd.summary
        })
        .to_owned(),
    }
}

/// The arguments of `cmd` that its help lists: all of them when any has a description, else none.
fn visible_arguments(cmd: &Cmd) -> &'static [Arg] {
    if cmd.args.iter().any(|arg| !arg.description.is_empty()) {
        cmd.args
    } else {
        &[]
    }
}

/// The usage line of the command at the end of `path`, with the names of its ancestors in front.
fn command_usage(path: &[&Cmd]) -> String {
    let Some((cmd, ancestors)) = path.split_last() else {
        return String::new();
    };
    let names: String = ancestors
        .iter()
        .map(|ancestor| format!("{} ", ancestor.name))
        .collect();
    let alias = cmd
        .aliases
        .first()
        .map_or(String::new(), |alias| format!("|{alias}"));
    format!("{names}{}{alias} {}", cmd.name, cmd.usage)
}

fn format_list(heading: &str, items: Vec<String>, output: &mut Vec<String>) {
    if items.is_empty() {
        return;
    }
    output.push(heading.to_owned());
    output.extend(items);
    output.push(String::new());
}

/// The groups of `visible` in the order a heading first appears, among all of the command's entries first and then among the visible ones.
fn group_items<'a, T>(
    all: impl Iterator<Item = &'a str>,
    visible: Vec<(&'a str, T)>,
) -> Vec<(&'a str, Vec<T>)> {
    let mut groups: Vec<(&str, Vec<T>)> = Vec::new();
    for heading in all {
        if !groups.iter().any(|(existing, _)| *existing == heading) {
            groups.push((heading, Vec::new()));
        }
    }
    for (heading, item) in visible {
        if let Some((_, items)) = groups.iter_mut().find(|(existing, _)| *existing == heading) {
            items.push(item);
        } else {
            groups.push((heading, vec![item]));
        }
    }
    groups
}

/// The help of the command at the end of `path`, as `helpInformation` returns it.
pub fn help_information(path: &[&Cmd]) -> String {
    let Some(cmd) = path.last() else {
        return String::new();
    };
    let options = visible_options(cmd);
    let rows = visible_commands(cmd);
    let arguments = visible_arguments(cmd);
    let term_width = options
        .iter()
        .map(|option| width(option.flags))
        .chain(rows.iter().map(|row| width(&subcommand_term(row))))
        .chain(arguments.iter().map(|arg| width(arg.name)))
        .max()
        .unwrap_or(0);

    let mut output = vec![format!("Usage: {}", command_usage(path)), String::new()];
    if !cmd.description.is_empty() {
        output.push(box_wrap(cmd.description, HELP_COLUMNS));
        output.push(String::new());
    }
    let argument_items = arguments
        .iter()
        .map(|arg| {
            format_item(
                arg.name,
                term_width,
                &argument_description(arg),
                HELP_COLUMNS,
            )
        })
        .collect();
    format_list("Arguments:", argument_items, &mut output);

    let option_groups = group_items(
        cmd.options
            .iter()
            .map(|option| option.group.unwrap_or("Options:")),
        options
            .iter()
            .map(|option| (option.group.unwrap_or("Options:"), *option))
            .collect(),
    );
    for (heading, members) in option_groups {
        let items = members
            .iter()
            .map(|option| {
                format_item(
                    option.flags,
                    term_width,
                    &option_description(option),
                    HELP_COLUMNS,
                )
            })
            .collect();
        format_list(heading, items, &mut output);
    }

    let command_groups = group_items(
        cmd.children.iter().map(|child| {
            if child.group.is_empty() {
                "Commands:"
            } else {
                child.group
            }
        }),
        rows.iter()
            .map(|row| {
                (
                    match row {
                        Row::Command(child) if !child.group.is_empty() => child.group,
                        _ => "Commands:",
                    },
                    row,
                )
            })
            .collect(),
    );
    for (heading, members) in command_groups {
        let items = members
            .iter()
            .map(|row| {
                format_item(
                    &subcommand_term(row),
                    term_width,
                    &subcommand_description(row),
                    HELP_COLUMNS,
                )
            })
            .collect();
        format_list(heading, items, &mut output);
    }
    output.join("\n")
}

/// Everything `outputHelp` writes for the command at the end of `path`: the texts added before, the help itself and the texts added after.
pub fn output_help(path: &[&Cmd]) -> String {
    let Some(cmd) = path.last() else {
        return String::new();
    };
    let mut out = String::new();
    for command in path {
        for text in command.before_all {
            out.push_str(text);
        }
    }
    for text in cmd.before {
        out.push_str(text);
    }
    out.push_str(&help_information(path));
    for text in cmd.after {
        out.push_str(text);
    }
    for command in path.iter().rev() {
        for text in command.after_all {
            out.push_str(text);
        }
    }
    out
}
