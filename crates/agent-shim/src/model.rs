//! The shapes the command table is made of.

/// Whether an option takes a value and whether the value may be left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Takes {
    /// A flag: `--json`.
    Nothing,
    /// A value that must follow: `--agent <agent>`.
    Required,
    /// A value that may follow: `--delay [duration]`.
    Optional,
}

/// A positional argument of a command.
#[derive(Debug)]
pub struct Arg {
    pub name: &'static str,
    pub required: bool,
    pub variadic: bool,
    pub description: &'static str,
    /// The default, as the JSON text `JSON.stringify` gives it.
    pub default_json: Option<&'static str>,
    /// The values the argument is limited to, or none.
    pub choices: &'static [&'static str],
    /// Whether the TypeScript implementation parses the value further, so that this parser accepts any value and leaves the check to the delegate.
    pub custom_parser: bool,
}

/// An option of a command.
#[derive(Debug)]
pub struct Opt {
    /// The flags as written in the help: `-V, --version`, `--agent <agent>`.
    pub flags: &'static str,
    pub long: Option<&'static str>,
    pub short: Option<&'static str>,
    pub description: &'static str,
    pub takes: Takes,
    /// Whether the flag is `--no-<name>`.
    pub negate: bool,
    pub variadic: bool,
    /// The default, as the JSON text `JSON.stringify` gives it.
    pub default_json: Option<&'static str>,
    pub hidden: bool,
    /// Whether the command refuses to run without it.
    pub mandatory: bool,
    /// The environment variable that supplies it.
    pub env: Option<&'static str>,
    /// The values the option is limited to, or none.
    pub choices: &'static [&'static str],
    /// The value a bare optional-value option takes, as JSON text.
    pub preset_json: Option<&'static str>,
    /// The help heading the option is listed under, `Options:` when absent.
    pub group: Option<&'static str>,
    /// Whether the TypeScript implementation parses the value further, so that this parser accepts any value and leaves the check to the delegate.
    pub custom_parser: bool,
}

/// A command, with everything beneath it.
#[derive(Debug)]
pub struct Cmd {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub description: &'static str,
    /// The one-line description of the command in its parent's list, when it differs from `description`.
    pub summary: &'static str,
    pub usage: &'static str,
    /// The help heading the command is listed under, `Commands:` when empty.
    pub group: &'static str,
    pub hidden: bool,
    /// Whether the first operand ends option parsing for the command.
    pub pass_through: bool,
    pub allow_unknown: bool,
    /// Whether the command lists and answers the implicit `help` subcommand.
    pub help_command: bool,
    /// Whether the command answers `-h` and `--help`.
    pub help_option: bool,
    /// Whether the command does something itself, as opposed to only grouping subcommands.
    pub has_action: bool,
    pub args: &'static [Arg],
    pub options: &'static [Opt],
    /// The text written before the help of this command and of every command beneath it.
    pub before_all: &'static [&'static str],
    pub before: &'static [&'static str],
    pub after: &'static [&'static str],
    pub after_all: &'static [&'static str],
    pub children: &'static [Cmd],
}

impl Opt {
    /// The option's name without its dashes: `version` for `-V, --version`.
    pub fn name(&self) -> &'static str {
        match (self.long, self.short) {
            (Some(long), _) => long.trim_start_matches("--"),
            (None, Some(short)) => short.trim_start_matches('-'),
            (None, None) => "",
        }
    }

    /// Whether `arg` is one of the option's flags.
    pub fn is(&self, arg: &str) -> bool {
        self.short == Some(arg) || self.long == Some(arg)
    }

    /// Whether the option is a plain flag, neither taking a value nor negating one.
    pub fn is_boolean(&self) -> bool {
        self.takes == Takes::Nothing && !self.negate
    }

    /// The key the option's value is stored under: its name in camel case, without a leading `no-` when it negates.
    pub fn attribute_name(&self) -> String {
        let name = self.name();
        let name = if self.negate {
            name.strip_prefix("no-").unwrap_or(name)
        } else {
            name
        };
        let mut out = String::new();
        let mut upper = false;
        for ch in name.chars() {
            if ch == '-' {
                upper = true;
            } else if upper {
                out.extend(ch.to_uppercase());
                upper = false;
            } else {
                out.push(ch);
            }
        }
        out
    }
}

impl Cmd {
    /// The subcommand called `name` or aliased to it.
    pub fn find_command(&self, name: &str) -> Option<&'static Cmd> {
        self.children
            .iter()
            .find(|child| child.name == name || child.aliases.contains(&name))
    }

    /// The option with the flag `arg`.
    pub fn find_option(&self, arg: &str) -> Option<&'static Opt> {
        self.options.iter().find(|option| option.is(arg))
    }
}
