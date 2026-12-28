//! The argument parser. It follows commander's rules for the command tree in `table`: which flags an option takes, how short flags group, where options end and operands begin, what the errors say, and when help or the version is printed instead of a command running.
//!
//! A value a command parses further (a duration, a pair, an anchor) is not checked here: the option or argument is marked `custom_parser` in the table and the command that runs reads the value itself.

use crate::cli::parsers::check_option_value;
use std::collections::BTreeMap;

use crate::help::{output_help, visible_options};
use crate::model::{Cmd, Opt, Takes};
use crate::table::ROOT;

/// What parsing the command line came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The parse ended without a command running: help, the version or an error was printed, and the process exits with `code`.
    Stopped {
        stdout: String,
        stderr: String,
        code: i32,
    },
    /// The command line names a command and is valid for it.
    Command(Parsed),
}

/// Where an option's recorded value came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptSource {
    Default,
    Cli,
    Env,
}

/// Value captured for one option (`attribute_name()` key).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptValue {
    Bool(bool),
    Values(Vec<String>),
}

/// Option value paired with whether it came from defaults, CLI argv, or environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedOpt {
    pub value: OptValue,
    pub source: OptSource,
    /// Whether a value of the option followed its own negation (`--no-credential --credential x`) and the option parses its values itself: the TypeScript hands such a parser the negation's `false` as the values collected so far, which a collecting parser cannot spread.
    pub collected_over_negation: bool,
}

/// A valid command line.
#[derive(Debug, PartialEq, Eq)]
pub struct Parsed {
    /// The names of the commands from the root to the one that runs.
    pub path: Vec<&'static str>,
    /// The operands and the unrecognised options that follow the command's name, in the order typed: what a command with a variadic argument receives.
    pub args: Vec<String>,
    /// Parsed options for the dispatched command keyed by Commander camelCase `attribute_name()`.
    pub options: BTreeMap<String, RecordedOpt>,
}

impl Parsed {
    /// Returns `true` when the boolean flag `attr` is `true` (whether by default or CLI).
    #[must_use]
    pub fn flag(&self, attr: &str) -> bool {
        matches!(
            self.options.get(attr),
            Some(RecordedOpt {
                value: OptValue::Bool(true),
                ..
            })
        )
    }

    /// Returns `Some(b)` only when `attr` was explicitly set/negated via CLI or env (not default).
    #[must_use]
    pub fn tri_bool(&self, attr: &str) -> Option<bool> {
        let rec = self.options.get(attr)?;
        if rec.source == OptSource::Default {
            return None;
        }
        match rec.value {
            OptValue::Bool(b) => Some(b),
            OptValue::Values(_) => None,
        }
    }

    /// Returns the last string value supplied for `attr` when given explicitly (CLI or env).
    #[must_use]
    pub fn str_opt(&self, attr: &str) -> Option<&str> {
        let rec = self.options.get(attr)?;
        if rec.source == OptSource::Default {
            return None;
        }
        match &rec.value {
            OptValue::Values(list) => list.last().map(String::as_str),
            OptValue::Bool(_) => None,
        }
    }

    /// Returns all values supplied in order for repeatable/variadic option `attr` when given explicitly.
    #[must_use]
    pub fn str_list(&self, attr: &str) -> Option<&[String]> {
        let rec = self.options.get(attr)?;
        if rec.source == OptSource::Default {
            return None;
        }
        match &rec.value {
            OptValue::Values(list) => Some(list.as_slice()),
            OptValue::Bool(_) => None,
        }
    }

    /// Whether a value of option `attr` followed its negation and the option parses its values itself (see [`RecordedOpt::collected_over_negation`]).
    #[must_use]
    pub fn collected_over_negation(&self, attr: &str) -> bool {
        self.options
            .get(attr)
            .is_some_and(|recorded| recorded.collected_over_negation)
    }

    /// Returns `true` when `--no-<name>` was explicitly passed (and not later overridden by `<name>`).
    #[must_use]
    pub fn is_negated(&self, attr: &str) -> bool {
        self.tri_bool(attr) == Some(false)
    }

    /// Returns `true` when `attr` was explicitly supplied by CLI or env.
    #[must_use]
    pub fn is_explicit(&self, attr: &str) -> bool {
        self.options
            .get(attr)
            .is_some_and(|r| r.source != OptSource::Default)
    }

    /// Returns `true` if any option other than those named in `skip` was explicitly passed.
    #[must_use]
    pub fn has_any_explicit_except(&self, skip: &[&str]) -> bool {
        self.options
            .iter()
            .any(|(k, v)| v.source != OptSource::Default && !skip.contains(&k.as_str()))
    }

    /// For options with both `--<opt> <val>` and `--no-<opt>`: `None` if absent/default, `Some(None)`
    /// if negated (`--no-<opt>`), `Some(Some(val))` if given a string value.
    #[must_use]
    pub fn opt_str_or_negated(&self, attr: &str) -> Option<Option<&str>> {
        let rec = self.options.get(attr)?;
        if rec.source == OptSource::Default {
            return None;
        }
        match &rec.value {
            OptValue::Bool(false) => Some(None),
            OptValue::Bool(true) => None,
            OptValue::Values(list) => Some(list.last().map(String::as_str)),
        }
    }

    /// Repeatable variant of [`Self::opt_str_or_negated`].
    #[must_use]
    pub fn opt_list_or_negated(&self, attr: &str) -> Option<Option<&[String]>> {
        let rec = self.options.get(attr)?;
        if rec.source == OptSource::Default {
            return None;
        }
        match &rec.value {
            OptValue::Bool(false) => Some(None),
            OptValue::Bool(true) => None,
            OptValue::Values(list) => Some(Some(list.as_slice())),
        }
    }
}

/// The parse reached a point where the process ends with this status.
struct Exit(i32);

/// One command on the path from the root, with the options it has seen.
struct Level {
    cmd: &'static Cmd,
    values: BTreeMap<String, RecordedOpt>,
}

struct Parser<'a> {
    version: &'a str,
    env: &'a dyn Fn(&str) -> Option<String>,
    stdout: String,
    stderr: String,
    levels: Vec<Level>,
}

/// Parses `args`, the arguments after the program's name, against the command table. `version` is what `--version` prints, and `env` reads the environment.
pub fn parse(args: &[String], version: &str, env: &dyn Fn(&str) -> Option<String>) -> Outcome {
    let mut parser = Parser {
        version,
        env,
        stdout: String::new(),
        stderr: String::new(),
        levels: Vec::new(),
    };
    parser.enter(&ROOT);
    match parser.parse_command(Vec::new(), args.to_vec()) {
        Ok(parsed) => Outcome::Command(parsed),
        Err(Exit(code)) => Outcome::Stopped {
            stdout: parser.stdout,
            stderr: parser.stderr,
            code,
        },
    }
}

fn is_maybe_option(arg: &str) -> bool {
    arg.encode_utf16().count() > 1 && arg.starts_with('-')
}

/// Whether `arg` is a number with a leading minus (`-1`, `-.5`, `-2e3`), which is an operand when no option takes a digit as its short flag.
fn looks_negative_number(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    let (mantissa, exponent) = match rest.find('e') {
        Some(at) => (&rest[..at], Some(&rest[at + 1..])),
        None => (rest, None),
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let mantissa_ok = digits(mantissa)
        || mantissa.split_once('.').is_some_and(|(whole, fraction)| {
            (whole.is_empty() || digits(whole)) && digits(fraction)
        });
    let exponent_ok =
        exponent.is_none_or(|text| digits(text.strip_prefix(['+', '-']).unwrap_or(text)));
    mantissa_ok && exponent_ok
}

fn edit_distance(a: &[char], b: &[char]) -> usize {
    const MAX_DISTANCE: usize = 3;
    if a.len().abs_diff(b.len()) > MAX_DISTANCE {
        return a.len().max(b.len());
    }
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for j in 1..=b.len() {
        for i in 1..=a.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[a.len()][b.len()]
}

/// The "did you mean" line for `word` among `candidates`, or nothing.
fn suggest_similar(word: &str, candidates: &[String]) -> String {
    const MAX_DISTANCE: usize = 3;
    const MIN_SIMILARITY: f64 = 0.4;
    let mut unique: Vec<&str> = Vec::new();
    for candidate in candidates {
        if !unique.contains(&candidate.as_str()) {
            unique.push(candidate);
        }
    }
    let searching_options = word.starts_with("--");
    let (word, unique): (&str, Vec<&str>) = if searching_options {
        (
            &word[2..],
            unique
                .iter()
                .map(|candidate| candidate.get(2..).unwrap_or(""))
                .collect(),
        )
    } else {
        (word, unique)
    };
    let word_chars: Vec<char> = word.chars().collect();
    let mut similar: Vec<&str> = Vec::new();
    let mut best = MAX_DISTANCE;
    for candidate in unique {
        let candidate_chars: Vec<char> = candidate.chars().collect();
        if candidate_chars.len() <= 1 {
            continue;
        }
        let distance = edit_distance(&word_chars, &candidate_chars);
        let length = word_chars.len().max(candidate_chars.len());
        let similarity = (length as f64 - distance as f64) / length as f64;
        if similarity > MIN_SIMILARITY {
            if distance < best {
                best = distance;
                similar = vec![candidate];
            } else if distance == best {
                similar.push(candidate);
            }
        }
    }
    similar.sort_unstable();
    let shown: Vec<String> = similar
        .iter()
        .map(|candidate| {
            if searching_options {
                format!("--{candidate}")
            } else {
                (*candidate).to_owned()
            }
        })
        .collect();
    match shown.len() {
        0 => String::new(),
        1 => format!("\n(Did you mean {}?)", shown[0]),
        _ => format!("\n(Did you mean one of {}?)", shown.join(", ")),
    }
}

fn default_opt_value(default_json: &str) -> OptValue {
    match serde_json::from_str::<serde_json::Value>(default_json) {
        Ok(serde_json::Value::Bool(b)) => OptValue::Bool(b),
        Ok(serde_json::Value::String(s)) => OptValue::Values(vec![s]),
        Ok(serde_json::Value::Array(arr)) => OptValue::Values(
            arr.into_iter()
                .filter_map(|v| match v {
                    serde_json::Value::String(s) => Some(s),
                    _ => None,
                })
                .collect(),
        ),
        Ok(serde_json::Value::Number(n)) => OptValue::Values(vec![n.to_string()]),
        _ => OptValue::Values(Vec::new()),
    }
}

impl Parser<'_> {
    fn enter(&mut self, cmd: &'static Cmd) {
        let mut values = BTreeMap::new();
        for option in cmd.options {
            if let Some(default_json) = option.default_json {
                values.insert(
                    option.attribute_name(),
                    RecordedOpt {
                        value: default_opt_value(default_json),
                        source: OptSource::Default,
                        collected_over_negation: false,
                    },
                );
            }
        }
        // A negatable option with no positive twin reads as true until it is negated.
        for option in cmd
            .options
            .iter()
            .filter(|option| option.negate && option.default_json.is_none())
        {
            let positive = option.long.map(|long| long.replacen("--no-", "--", 1));
            let has_positive = positive.is_some_and(|flag| cmd.find_option(&flag).is_some());
            if !has_positive {
                values
                    .entry(option.attribute_name())
                    .or_insert(RecordedOpt {
                        value: OptValue::Bool(true),
                        source: OptSource::Default,
                        collected_over_negation: false,
                    });
            }
        }
        self.levels.push(Level { cmd, values });
    }

    fn cmd(&self) -> &'static Cmd {
        self.levels.last().map_or(&ROOT, |level| level.cmd)
    }

    fn path(&self) -> Vec<&'static Cmd> {
        self.levels.iter().map(|level| level.cmd).collect()
    }

    /// Prints the help of the current command, to standard error when `error`, and ends the parse.
    fn help(&mut self, error: bool) -> Exit {
        let text = output_help(&self.path());
        if error {
            self.stderr.push_str(&text);
            Exit(1)
        } else {
            self.stdout.push_str(&text);
            Exit(0)
        }
    }

    /// Prints `message` as an error and ends the parse.
    fn error(&mut self, message: &str) -> Exit {
        self.stderr.push_str(message);
        self.stderr.push('\n');
        Exit(1)
    }

    fn negative_number_is_operand(&self, arg: &str) -> bool {
        looks_negative_number(arg)
            && !self.levels.iter().any(|level| {
                level
                    .cmd
                    .options
                    .iter()
                    .filter_map(|option| option.short)
                    .any(|short| short.len() == 2 && short.as_bytes()[1].is_ascii_digit())
            })
    }

    fn find_option(&self, arg: &str) -> Option<&'static Opt> {
        self.cmd().find_option(arg)
    }

    /// Records an option seen on the command line or in the environment and checks the value against the option's choices.
    fn handle_option(
        &mut self,
        option: &'static Opt,
        value: Option<&str>,
        source: OptSource,
    ) -> Result<(), Exit> {
        if source == OptSource::Cli && option.long == Some("--version") && self.levels.len() == 1 {
            self.stdout.push_str(self.version);
            self.stdout.push('\n');
            return Err(Exit(0));
        }
        if let Some(value) = value
            && !option.choices.is_empty()
            && !option.choices.contains(&value)
        {
            let allowed = format!("Allowed choices are {}.", option.choices.join(", "));
            let message = match source {
                OptSource::Env => format!(
                    "error: option '{}' value '{value}' from env '{}' is invalid. {allowed}",
                    option.flags,
                    option.env.unwrap_or("")
                ),
                _ => format!(
                    "error: option '{}' argument '{value}' is invalid. {allowed}",
                    option.flags
                ),
            };
            return Err(self.error(&message));
        }
        if let Some(value) = value
            && source == OptSource::Cli
            && option.custom_parser
            && let [.., noun, verb] = self.levels.as_slice()
            && let Some(long) = option.long
            && let Err(error) =
                check_option_value((noun.cmd.name, verb.cmd.name), long, option.flags, value)
        {
            return Err(self.error(&error.to_string()));
        }
        if let Some(level) = self.levels.last_mut() {
            let attr = option.attribute_name();
            if option.takes == Takes::Nothing {
                level.values.insert(
                    attr,
                    RecordedOpt {
                        value: OptValue::Bool(!option.negate),
                        source,
                        collected_over_negation: false,
                    },
                );
            } else if let Some(val) = value {
                match level.values.get_mut(&attr) {
                    Some(existing) if existing.source == source => match existing.value {
                        OptValue::Values(ref mut list) => list.push(val.to_owned()),
                        OptValue::Bool(negated) => {
                            existing.value = OptValue::Values(vec![val.to_owned()]);
                            existing.collected_over_negation = option.custom_parser && !negated;
                        }
                    },
                    _ => {
                        level.values.insert(
                            attr,
                            RecordedOpt {
                                value: OptValue::Values(vec![val.to_owned()]),
                                source,
                                collected_over_negation: false,
                            },
                        );
                    }
                }
            } else {
                level.values.insert(
                    attr,
                    RecordedOpt {
                        value: OptValue::Bool(true),
                        source,
                        collected_over_negation: false,
                    },
                );
            }
        }
        Ok(())
    }

    /// Splits `args` into operands and the arguments it could not place, handling every option it recognises on the way.
    fn parse_options(&mut self, args: &[String]) -> Result<(Vec<String>, Vec<String>), Exit> {
        let cmd = self.cmd();
        let mut operands: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        let mut to_unknown = false;
        let mut active_variadic: Option<&'static Opt> = None;
        let mut group: Option<String> = None;
        let mut i = 0;
        while i < args.len() || group.is_some() {
            let arg: String = match group.take() {
                Some(grouped) => grouped,
                None => {
                    i += 1;
                    args[i - 1].clone()
                }
            };
            if arg == "--" {
                let dest = if to_unknown {
                    &mut unknown
                } else {
                    &mut operands
                };
                if to_unknown {
                    dest.push(arg);
                }
                dest.extend(args[i..].iter().cloned());
                break;
            }
            if let Some(option) = active_variadic
                && (!is_maybe_option(&arg) || self.negative_number_is_operand(&arg))
            {
                self.handle_option(option, Some(&arg), OptSource::Cli)?;
                continue;
            }
            active_variadic = None;

            if is_maybe_option(&arg)
                && let Some(option) = self.find_option(&arg)
            {
                match option.takes {
                    Takes::Required => {
                        let Some(value) = args.get(i) else {
                            return Err(self.error(&format!(
                                "error: option '{}' argument missing",
                                option.flags
                            )));
                        };
                        i += 1;
                        self.handle_option(option, Some(value), OptSource::Cli)?;
                    }
                    Takes::Optional => {
                        let value = args.get(i).filter(|next| {
                            !is_maybe_option(next) || self.negative_number_is_operand(next)
                        });
                        if value.is_some() {
                            i += 1;
                        }
                        self.handle_option(option, value.map(String::as_str), OptSource::Cli)?;
                    }
                    Takes::Nothing => self.handle_option(option, None, OptSource::Cli)?,
                }
                active_variadic = if option.variadic { Some(option) } else { None };
                continue;
            }

            let chars: Vec<char> = arg.chars().collect();
            if chars.len() > 2
                && chars[0] == '-'
                && chars[1] != '-'
                && let Some(option) = self.find_option(&format!("-{}", chars[1]))
            {
                let rest: String = chars[2..].iter().collect();
                if option.takes == Takes::Required {
                    self.handle_option(option, Some(&rest), OptSource::Cli)?;
                } else {
                    self.handle_option(option, None, OptSource::Cli)?;
                    group = Some(format!("-{rest}"));
                }
                continue;
            }

            if let Some(equals) = arg.find('=')
                && arg.starts_with("--")
                && equals > 2
                && let Some(option) = self.find_option(&arg[..equals])
                && option.takes != Takes::Nothing
            {
                self.handle_option(option, Some(&arg[equals + 1..]), OptSource::Cli)?;
                continue;
            }

            if !to_unknown
                && is_maybe_option(&arg)
                && !(cmd.children.is_empty() && self.negative_number_is_operand(&arg))
            {
                to_unknown = true;
            }

            if operands.is_empty() && unknown.is_empty() {
                if cmd.find_command(&arg).is_some() {
                    operands.push(arg);
                    unknown.extend(args[i..].iter().cloned());
                    break;
                }
                if cmd.help_command && arg == "help" {
                    operands.push(arg);
                    operands.extend(args[i..].iter().cloned());
                    break;
                }
            }

            if cmd.pass_through {
                let dest = if to_unknown {
                    &mut unknown
                } else {
                    &mut operands
                };
                dest.push(arg);
                dest.extend(args[i..].iter().cloned());
                break;
            }

            if to_unknown {
                unknown.push(arg)
            } else {
                operands.push(arg)
            }
        }
        Ok((operands, unknown))
    }

    /// Reads the options that the environment supplies and the command line did not.
    fn parse_options_env(&mut self) -> Result<(), Exit> {
        let cmd = self.cmd();
        for option in cmd.options {
            let Some(name) = option.env else {
                continue;
            };
            let Some(value) = (self.env)(name) else {
                continue;
            };
            let current = self.levels.last().and_then(|level| {
                level
                    .values
                    .get(&option.attribute_name())
                    .map(|rec| rec.source)
            });
            if current != Some(OptSource::Cli) {
                let value = (option.takes != Takes::Nothing).then_some(value);
                self.handle_option(option, value.as_deref(), OptSource::Env)?;
            }
        }
        Ok(())
    }

    fn check_mandatory_options(&mut self) -> Result<(), Exit> {
        for index in (0..self.levels.len()).rev() {
            let missing = {
                let level = &self.levels[index];
                level.cmd.options.iter().find(|option| {
                    option.mandatory && !level.values.contains_key(&option.attribute_name())
                })
            };
            if let Some(option) = missing {
                return Err(self.error(&format!(
                    "error: required option '{}' not specified",
                    option.flags
                )));
            }
        }
        Ok(())
    }

    fn unknown_option(&mut self, flag: &str) -> Result<(), Exit> {
        let cmd = self.cmd();
        if cmd.allow_unknown {
            return Ok(());
        }
        let suggestion = if flag.starts_with("--") {
            let candidates: Vec<String> = visible_options(cmd)
                .iter()
                .filter_map(|option| option.long)
                .map(str::to_owned)
                .collect();
            suggest_similar(flag, &candidates)
        } else {
            String::new()
        };
        Err(self.error(&format!("error: unknown option '{flag}'{suggestion}")))
    }

    fn unknown_command(&mut self, name: &str) -> Exit {
        let cmd = self.cmd();
        let mut candidates: Vec<String> = Vec::new();
        for child in cmd.children.iter().filter(|child| !child.hidden) {
            candidates.push(child.name.to_owned());
            if let Some(alias) = child.aliases.first() {
                candidates.push((*alias).to_owned());
            }
        }
        if cmd.help_command {
            candidates.push("help".to_owned());
        }
        let suggestion = suggest_similar(name, &candidates);
        self.error(&format!("error: unknown command '{name}'{suggestion}"))
    }

    /// Checks the arguments a command received against the ones it declares.
    fn check_arguments(&mut self, args: &[String]) -> Result<(), Exit> {
        let cmd = self.cmd();
        for (index, declared) in cmd.args.iter().enumerate() {
            if declared.required && args.get(index).is_none() {
                return Err(self.error(&format!(
                    "error: missing required argument '{}'",
                    declared.name
                )));
            }
        }
        if cmd.args.last().is_some_and(|last| last.variadic) {
            return Ok(());
        }
        if args.len() > cmd.args.len() {
            let expected = cmd.args.len();
            let plural = if expected == 1 { "" } else { "s" };
            let for_subcommand = if self.levels.len() > 1 {
                format!(" for '{}'", cmd.name)
            } else {
                String::new()
            };
            let message = format!(
                "error: too many arguments{for_subcommand}. Expected {expected} argument{plural} but got {}: {}.",
                args.len(),
                args.join(", ")
            );
            return Err(self.error(&message));
        }
        Ok(())
    }

    fn output_help_if_requested(&mut self, args: &[String]) -> Result<(), Exit> {
        let cmd = self.cmd();
        if cmd.help_option
            && args.iter().any(|arg| arg == "-h" || arg == "--help")
            && cmd.find_option("-h").is_none()
        {
            return Err(self.help(false));
        }
        Ok(())
    }

    fn dispatch_subcommand(
        &mut self,
        name: &str,
        operands: Vec<String>,
        unknown: Vec<String>,
    ) -> Result<Parsed, Exit> {
        let Some(sub) = self.cmd().find_command(name) else {
            return Err(self.help(true));
        };
        self.enter(sub);
        self.parse_command(operands, unknown)
    }

    fn parse_command(
        &mut self,
        operands: Vec<String>,
        unknown: Vec<String>,
    ) -> Result<Parsed, Exit> {
        let cmd = self.cmd();
        let (more_operands, unknown) = self.parse_options(&unknown)?;
        self.parse_options_env()?;
        let mut operands = operands;
        operands.extend(more_operands);
        let args: Vec<String> = operands.iter().chain(unknown.iter()).cloned().collect();

        if let Some(first) = operands.first() {
            if cmd.find_command(first).is_some() {
                return self.dispatch_subcommand(&first.clone(), operands[1..].to_vec(), unknown);
            }
            if cmd.help_command && first == "help" {
                return match operands.get(1) {
                    None => Err(self.help(false)),
                    Some(name) => {
                        if let Some(sub) = cmd.find_command(name) {
                            self.enter(sub);
                            return Err(self.help(false));
                        }
                        self.dispatch_subcommand(
                            &name.clone(),
                            Vec::new(),
                            vec!["--help".to_owned()],
                        )
                    }
                };
            }
        }
        if !cmd.children.is_empty() && args.is_empty() && !cmd.has_action {
            return Err(self.help(true));
        }

        self.output_help_if_requested(&unknown)?;
        self.check_mandatory_options()?;

        let path: Vec<&'static str> = self.levels.iter().map(|level| level.cmd.name).collect();
        let options = self
            .levels
            .last()
            .map(|level| level.values.clone())
            .unwrap_or_default();
        let finish = |args: Vec<String>| Parsed {
            path: path.clone(),
            args,
            options: options.clone(),
        };
        if cmd.has_action {
            if let Some(flag) = unknown.first() {
                self.unknown_option(flag)?;
            }
            self.check_arguments(&args)?;
            return Ok(finish(args));
        }
        if !operands.is_empty() {
            if !cmd.children.is_empty() {
                return Err(self.unknown_command(&args[0]));
            }
            if let Some(flag) = unknown.first() {
                self.unknown_option(flag)?;
            }
            self.check_arguments(&args)?;
            return Ok(finish(args));
        }
        if let Some(flag) = unknown.first() {
            self.unknown_option(flag)?;
        }
        if !cmd.children.is_empty() {
            return Err(self.help(true));
        }
        self.check_arguments(&args)?;
        Ok(finish(args))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &[&str]) -> Parsed {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        match parse(&args, "1.0.0", &|_| None) {
            Outcome::Command(parsed) => parsed,
            other @ Outcome::Stopped { .. } => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_value_the_command_parses_itself_is_marked_when_it_follows_its_negation() {
        let after = command(&[
            "identity",
            "set",
            "work",
            "--no-credential",
            "--credential",
            "env:X",
        ]);
        assert!(after.collected_over_negation("credential"));
        assert!(!after.is_negated("credential"));
        let before = command(&[
            "identity",
            "set",
            "work",
            "--credential",
            "env:X",
            "--no-credential",
        ]);
        assert!(!before.collected_over_negation("credential"));
        assert!(before.is_negated("credential"));
        // A value the parser itself reads alone has nothing to collect over.
        let plain = command(&["identity", "set", "work", "--no-label", "--label", "x"]);
        assert!(!plain.collected_over_negation("label"));
    }
}
