//! The process's environment under the names the code looks it up by: Windows ignores the case of a variable's name, and spells the search path `Path`, where a map does not.

use std::collections::BTreeMap;

/// The variables the code reads by name, apart from those of [`READ_FAMILIES`].
const READ_NAMES: [&str; 14] = [
    "DEBUG",
    "ENABLE_TOOL_SEARCH",
    "FORCE_COLOR",
    "HOME",
    "HTTPS_PROXY",
    "LANG",
    "LC_ALL",
    "LC_MESSAGES",
    "NO_COLOR",
    "NO_PROXY",
    "OP_SERVICE_ACCOUNT_TOKEN",
    "PATH",
    "PATHEXT",
    "USERPROFILE",
];

/// The prefixes of the variables this tool, the clients it launches and headroom define.
const READ_FAMILIES: [&str; 8] = [
    "AGENT_SHIM_",
    "ANTHROPIC_",
    "CLAUDE_",
    "CODEX_",
    "HEADROOM_",
    "NODE_",
    "OPENAI_",
    "BASH_",
];

/// `variables` as a map. Where the system ignores the case of a name, one the code reads is put under the spelling the code uses, and every other keeps its own, which a case-sensitive program started with this environment may look for. Of several spellings of one name the first counts, as it does for the system.
pub fn collect(
    variables: impl IntoIterator<Item = (String, String)>,
    ignores_case: bool,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (name, value) in variables {
        let name = if ignores_case {
            spelling_read(name)
        } else {
            name
        };
        env.entry(name).or_insert(value);
    }
    env
}

fn spelling_read(name: String) -> String {
    let upper = name.to_ascii_uppercase();
    let read = READ_NAMES.contains(&upper.as_str())
        || READ_FAMILIES.iter().any(|family| upper.starts_with(family));
    if read { upper } else { name }
}

/// Whether two names are one variable on this system.
pub fn same_variable(left: &str, right: &str) -> bool {
    same_variable_on(left, right, cfg!(windows))
}

fn same_variable_on(left: &str, right: &str, ignores_case: bool) -> bool {
    left == right || ignores_case && left.eq_ignore_ascii_case(right)
}

/// The value of a variable a person names in a configuration file, or of one that may be held under another spelling.
pub fn value_of<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a String> {
    value_on(env, name, cfg!(windows))
}

fn value_on<'a>(
    env: &'a BTreeMap<String, String>,
    name: &str,
    ignores_case: bool,
) -> Option<&'a String> {
    env.get(name).or_else(|| {
        env.iter()
            .find(|(known, _)| same_variable_on(known, name, ignores_case))
            .map(|(_, value)| value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(pairs: &[(&str, &str)], ignores_case: bool) -> BTreeMap<String, String> {
        collect(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
            ignores_case,
        )
    }

    #[test]
    fn the_windows_search_path_is_found_under_the_name_the_code_reads() {
        let env = given(
            &[
                ("Path", r"C:\shims"),
                ("PathExt", ".EXE"),
                ("anthropic_api_key", "made-up"),
            ],
            true,
        );
        assert_eq!(env.get("PATH").map(String::as_str), Some(r"C:\shims"));
        assert_eq!(env.get("PATHEXT").map(String::as_str), Some(".EXE"));
        assert!(env.contains_key("ANTHROPIC_API_KEY"));
        assert!(!env.contains_key("Path"), "one variable has one spelling");
    }

    #[test]
    fn a_variable_the_code_does_not_read_keeps_its_spelling() {
        let env = given(&[("ProgramData", r"C:\ProgramData")], true);
        assert!(env.contains_key("ProgramData"));
        assert_eq!(
            value_on(&env, "PROGRAMDATA", true).map(String::as_str),
            Some(r"C:\ProgramData")
        );
        assert_eq!(value_on(&env, "PROGRAMDATA", false), None);
    }

    #[test]
    fn names_that_differ_in_case_stay_apart_where_the_system_tells_them_apart() {
        let env = given(&[("Path", "a"), ("PATH", "b")], false);
        assert_eq!(env.len(), 2);
        assert_eq!(env.get("PATH").map(String::as_str), Some("b"));
    }

    #[test]
    fn the_first_of_two_spellings_counts() {
        let env = given(&[("Path", "a"), ("PATH", "b")], true);
        assert_eq!(env.get("PATH").map(String::as_str), Some("a"));
        assert_eq!(env.len(), 1);
    }
}
