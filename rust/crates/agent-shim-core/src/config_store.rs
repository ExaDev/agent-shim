//! Writing a configuration file the way `JSON.stringify(value, null, 2)` writes it, and the atomic store around it: the text, the shallow patch, the keys a newer release put there and this one ignored, and the write that never leaves a half-written file.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::canonical_json::write_string;
use crate::config_read::{Ordered, enumerated, parse_ordered};
use crate::numbers::js_number_string;

fn write_pretty(value: &Ordered, depth: usize, out: &mut String) {
    let pad = |level: usize, out: &mut String| out.push_str(&"  ".repeat(level));
    match value {
        Ordered::Plain(Value::Null) => out.push_str("null"),
        Ordered::Plain(Value::Bool(flag)) => out.push_str(if *flag { "true" } else { "false" }),
        Ordered::Plain(Value::String(text)) => write_string(text, out),
        Ordered::Plain(Value::Number(number)) => match number.as_f64() {
            Some(figure) if figure.is_finite() => out.push_str(&js_number_string(figure)),
            _ => out.push_str("null"),
        },
        Ordered::Plain(Value::Array(items)) => {
            let ordered: Vec<Ordered> = items.iter().map(to_ordered).collect();
            write_pretty(&Ordered::Array(ordered), depth, out);
        }
        Ordered::Plain(Value::Object(members)) => {
            let ordered: Vec<(String, Ordered)> = members
                .iter()
                .map(|(name, member)| (name.clone(), to_ordered(member)))
                .collect();
            write_pretty(&Ordered::Object(ordered), depth, out);
        }
        Ordered::Number(figure) if figure.is_finite() => out.push_str(&js_number_string(*figure)),
        Ordered::Number(_) => out.push_str("null"),
        Ordered::Array(items) if items.is_empty() => out.push_str("[]"),
        Ordered::Array(items) => {
            out.push_str("[\n");
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push_str(",\n");
                }
                pad(depth + 1, out);
                write_pretty(item, depth + 1, out);
            }
            out.push('\n');
            pad(depth, out);
            out.push(']');
        }
        Ordered::Object(members) if members.is_empty() => out.push_str("{}"),
        Ordered::Object(members) => {
            out.push_str("{\n");
            for (at, name) in enumerated(members).iter().enumerate() {
                if at > 0 {
                    out.push_str(",\n");
                }
                pad(depth + 1, out);
                write_string(name, out);
                out.push_str(": ");
                if let Some((_, member)) = members.iter().find(|(known, _)| known == name) {
                    write_pretty(member, depth + 1, out);
                }
            }
            out.push('\n');
            pad(depth, out);
            out.push('}');
        }
    }
}

/// `value` as pretty-printed JSON with a closing newline, members in the order JavaScript lists them (array indices first, ascending, then the rest as written).
pub(crate) fn pretty_text(value: &Ordered) -> String {
    let mut out = String::new();
    write_pretty(value, 0, &mut out);
    out.push('\n');
    out
}

/// The text of a JSON document written back as a config file is: read as `JSON.parse` reads it, written as `JSON.stringify(value, null, 2)` plus a newline. Nothing when the text is not JSON.
pub fn rewrite_pretty(text: &str) -> Option<String> {
    parse_ordered(text).map(|parsed| pretty_text(&parsed))
}

/// `{ ...existing, ...patch }` for two objects given as JSON text, written as a config file: a key of the patch replaces the one of the same name in place, a new key goes last. Nothing when either is not an object.
pub fn merge_patch_text(existing: &str, patch: &str) -> Option<String> {
    let (Ordered::Object(mut members), Ordered::Object(replacements)) =
        (parse_ordered(existing)?, parse_ordered(patch)?)
    else {
        return None;
    };
    for (name, value) in replacements {
        match members.iter_mut().find(|(known, _)| *known == name) {
            Some(slot) => slot.1 = value,
            None => members.push((name, value)),
        }
    }
    Some(pretty_text(&Ordered::Object(members)))
}

/// Keys a file carries that the schema does not know, and where in the file they sit.
pub struct IgnoredKeys {
    /// The path to the object holding the keys, empty for the file's top level.
    pub path: Vec<String>,
    pub keys: Vec<String>,
    /// What each ignored key held, so a write can put it back.
    pub values: Vec<(String, Value)>,
}

/// The ignored keys as one sentence naming the file and where each sits.
pub fn describe_ignored_keys(file: &str, ignored: &[IgnoredKeys]) -> String {
    let places: Vec<String> = ignored
        .iter()
        .map(|entry| {
            let prefix = if entry.path.is_empty() {
                String::new()
            } else {
                format!("{}.", entry.path.join("."))
            };
            format!("{prefix}{}", entry.keys.join(", "))
        })
        .collect();
    format!(
        "{file} has settings this version of agent-shim does not know and ignores: {}. A newer release may read them.",
        places.join("; ")
    )
}

fn to_ordered(value: &Value) -> Ordered {
    Ordered::Plain(value.clone())
}

fn holder<'a>(value: &'a mut Ordered, path: &[String]) -> Option<&'a mut Vec<(String, Ordered)>> {
    let mut at = value;
    for step in path {
        let Ordered::Object(members) = at else {
            return None;
        };
        at = &mut members.iter_mut().find(|(name, _)| name == step)?.1;
    }
    match at {
        Ordered::Object(members) => Some(members),
        _ => None,
    }
}

/// `value`, given as JSON text, with the ignored keys put back wherever the object that held them still exists, written as a config file. A put-back key replaces the one of the same name in place, else goes last.
pub fn restore_ignored_text(value: &str, ignored: &[IgnoredKeys]) -> Option<String> {
    let mut restored = parse_ordered(value)?;
    for entry in ignored {
        if let Some(members) = holder(&mut restored, &entry.path) {
            for (key, held) in &entry.values {
                let held = to_ordered(held);
                match members.iter_mut().find(|(name, _)| name == key) {
                    Some(slot) => slot.1 = held,
                    None => members.push((key.clone(), held)),
                }
            }
        }
    }
    Some(pretty_text(&restored))
}

/// The file operations a store needs, so a test can fail the rename between the write and the move.
pub trait StoreFs {
    fn write_utf8(&self, path: &Path, contents: &str) -> std::io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()>;
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()>;
    /// Removes a file, succeeding when it is already gone.
    fn remove_file(&self, path: &Path) -> std::io::Result<()>;
}

/// The temporary name beside `file`: the file's own name, the process and a caller-chosen unique token, so two writers never share one.
pub fn temp_path(file: &Path, pid: u32, token: &str) -> PathBuf {
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    file.with_file_name(format!(".{name}.{pid}.{token}.tmp"))
}

/// Writes `contents` to `file` by writing a temporary file in the same directory and renaming it over, so an interrupted write leaves the original untouched. A failed rename removes the temporary file and returns the error.
pub fn write_text_atomic(
    store: &dyn StoreFs,
    file: &Path,
    contents: &str,
    pid: u32,
    token: &str,
) -> std::io::Result<()> {
    if let Some(directory) = file
        .parent()
        .filter(|directory| !directory.as_os_str().is_empty())
    {
        store.create_dir_all(directory)?;
    }
    let temporary = temp_path(file, pid, token);
    store.write_utf8(&temporary, contents)?;
    if let Err(error) = store.rename(&temporary, file) {
        store.remove_file(&temporary)?;
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Recording {
        calls: RefCell<Vec<String>>,
        fail_rename: bool,
    }

    impl StoreFs for Recording {
        fn write_utf8(&self, path: &Path, _: &str) -> std::io::Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("write {}", path.display()));
            Ok(())
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("rename {} {}", from.display(), to.display()));
            if self.fail_rename {
                Err(std::io::Error::other("refused"))
            } else {
                Ok(())
            }
        }
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("mkdir {}", path.display()));
            Ok(())
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            self.calls
                .borrow_mut()
                .push(format!("remove {}", path.display()));
            Ok(())
        }
    }

    #[test]
    fn a_write_goes_through_a_sibling_temporary_file() {
        let store = Recording {
            calls: RefCell::new(Vec::new()),
            fail_rename: false,
        };
        write_text_atomic(&store, Path::new("/d/c.json"), "{}", 7, "u").expect("writes");
        assert_eq!(
            *store.calls.borrow(),
            [
                "mkdir /d",
                "write /d/.c.json.7.u.tmp",
                "rename /d/.c.json.7.u.tmp /d/c.json"
            ]
        );
    }

    #[test]
    fn a_failed_rename_removes_the_temporary_file_and_reports_the_error() {
        let store = Recording {
            calls: RefCell::new(Vec::new()),
            fail_rename: true,
        };
        let error =
            write_text_atomic(&store, Path::new("/d/c.json"), "{}", 7, "u").expect_err("fails");
        assert_eq!(error.to_string(), "refused");
        assert_eq!(
            store.calls.borrow().last().map(String::as_str),
            Some("remove /d/.c.json.7.u.tmp")
        );
    }
}
