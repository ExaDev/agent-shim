//! Additive CA trust bundle resolution (`NODE_EXTRA_CA_CERTS` / `HEADROOM_CA_BUNDLE`),
//! matching `src/frontdoor/trust.ts`.

use std::io;
use std::path::{Component, Path, PathBuf};

use agent_shim_core::sha256::{hex, sha256};

/// How many hex digits of the combined bundle's SHA-256 name its file:
/// enough that two different bundles never share a name on one machine.
const BUNDLE_NAME_HEX_DIGITS: usize = 16;

/// The file effects resolving a trust bundle needs, injected so decisions run against fakes.
pub trait TrustBundleFs {
    /// Reads a file as UTF-8 text.
    fn read_file_utf8(&self, file: &Path) -> io::Result<String>;
    /// Whether a file exists.
    fn exists(&self, file: &Path) -> bool;
    /// Creates a directory and any missing parents.
    fn mkdirp(&self, dir: &Path) -> io::Result<()>;
    /// Writes a file atomically (a reader never sees a partial bundle).
    fn write_file_atomic(&self, file: &Path, contents: &str) -> io::Result<()>;
}

/// Real filesystem implementation of [`TrustBundleFs`].
#[derive(Debug, Default, Clone, Copy)]
pub struct RealTrustBundleFs;

impl TrustBundleFs for RealTrustBundleFs {
    fn read_file_utf8(&self, file: &Path) -> io::Result<String> {
        std::fs::read_to_string(file)
    }

    fn exists(&self, file: &Path) -> bool {
        file.exists()
    }

    fn mkdirp(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)
    }

    fn write_file_atomic(&self, file: &Path, contents: &str) -> io::Result<()> {
        let parent = file.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "bundle path has no parent")
        })?;
        std::fs::create_dir_all(parent)?;
        let pid = std::process::id();
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bundle.pem");
        let tmp = parent.join(format!(".{name}.tmp.{pid}"));
        std::fs::write(&tmp, contents.as_bytes())?;
        if let Err(err) = std::fs::rename(&tmp, file) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }
}

/// The CA bundle a child is pointed at through an additive trust variable
/// (`NODE_EXTRA_CA_CERTS` or `HEADROOM_CA_BUNDLE`), and an optional warning when
/// an inherited file could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustBundle {
    pub path: PathBuf,
    pub warning: Option<String>,
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                } else {
                    stack.push(comp);
                }
            }
            _ => stack.push(comp),
        }
    }
    stack.into_iter().collect()
}

fn resolve_abs(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_path(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        normalize_path(&cwd.join(path))
    } else {
        normalize_path(path)
    }
}

/// Decides the file an additive trust variable names for a child.
///
/// # Errors
///
/// Returns any I/O error raised when reading `ca_cert_file` or persisting a newly
/// combined bundle file.
pub fn resolve_trust_bundle(
    ca_cert_file: &Path,
    bundles_dir: &Path,
    variable: &str,
    inherited: Option<&str>,
    fs: &dyn TrustBundleFs,
) -> io::Result<TrustBundle> {
    let Some(inherited) = inherited.filter(|v| !v.is_empty()) else {
        return Ok(TrustBundle {
            path: ca_cert_file.to_path_buf(),
            warning: None,
        });
    };
    let inherited_path = Path::new(inherited);
    if resolve_abs(inherited_path) == resolve_abs(ca_cert_file) {
        return Ok(TrustBundle {
            path: ca_cert_file.to_path_buf(),
            warning: None,
        });
    }

    let ca_pem = fs.read_file_utf8(ca_cert_file)?;
    let inherited_pem = match fs.read_file_utf8(inherited_path) {
        Ok(pem) => pem,
        Err(err) => {
            return Ok(TrustBundle {
                path: ca_cert_file.to_path_buf(),
                warning: Some(format!(
                    "agent-shim: {variable} names {inherited}, which could not be read ({err}); the child trusts agent-shim's front-door CA on top of the system store, and nothing from that file"
                )),
            });
        }
    };

    if inherited_pem.contains(ca_pem.trim()) {
        return Ok(TrustBundle {
            path: inherited_path.to_path_buf(),
            warning: None,
        });
    }

    let trimmed = inherited_pem.trim_end();
    let combined = format!("{trimmed}\n{ca_pem}");
    let digest = hex(&sha256(combined.as_bytes()));
    let bundle = bundles_dir.join(format!("{}.pem", &digest[..BUNDLE_NAME_HEX_DIGITS]));
    if !fs.exists(&bundle) {
        fs.mkdirp(bundles_dir)?;
        fs.write_file_atomic(&bundle, &combined)?;
    }
    Ok(TrustBundle {
        path: bundle,
        warning: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    const CA_FILE: &str = "/home/testuser/.agent-shim/frontdoor/ca/ca.pem";
    const BUNDLES_DIR: &str = "/home/testuser/.agent-shim/frontdoor/ca/bundles";
    const CA_PEM: &str = "-----BEGIN CERTIFICATE-----\nagent-shim-ca\n-----END CERTIFICATE-----\n";
    const CORPORATE_PEM: &str =
        "-----BEGIN CERTIFICATE-----\ncorporate-proxy-ca\n-----END CERTIFICATE-----\n";

    struct MemoryFs {
        files: RefCell<BTreeMap<PathBuf, String>>,
        writes: RefCell<Vec<PathBuf>>,
    }

    impl MemoryFs {
        fn new(initial: &[(&str, &str)]) -> Self {
            let mut files = BTreeMap::new();
            for (k, v) in initial {
                files.insert(PathBuf::from(k), (*v).to_owned());
            }
            Self {
                files: RefCell::new(files),
                writes: RefCell::new(Vec::new()),
            }
        }
    }

    impl TrustBundleFs for MemoryFs {
        fn read_file_utf8(&self, file: &Path) -> io::Result<String> {
            self.files.borrow().get(file).cloned().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "ENOENT: no such file or directory, open '{}'",
                        file.display()
                    ),
                )
            })
        }

        fn exists(&self, file: &Path) -> bool {
            self.files.borrow().contains_key(file)
        }

        fn mkdirp(&self, _dir: &Path) -> io::Result<()> {
            Ok(())
        }

        fn write_file_atomic(&self, file: &Path, contents: &str) -> io::Result<()> {
            self.writes.borrow_mut().push(file.to_path_buf());
            self.files
                .borrow_mut()
                .insert(file.to_path_buf(), contents.to_owned());
            Ok(())
        }
    }

    #[test]
    fn uses_ca_file_when_inherited_absent_or_empty() {
        let fs = MemoryFs::new(&[(CA_FILE, CA_PEM)]);
        let a = resolve_trust_bundle(
            Path::new(CA_FILE),
            Path::new(BUNDLES_DIR),
            "NODE_EXTRA_CA_CERTS",
            None,
            &fs,
        )
        .unwrap();
        assert_eq!(a.path, Path::new(CA_FILE));
        assert_eq!(a.warning, None);

        let b = resolve_trust_bundle(
            Path::new(CA_FILE),
            Path::new(BUNDLES_DIR),
            "NODE_EXTRA_CA_CERTS",
            Some(""),
            &fs,
        )
        .unwrap();
        assert_eq!(b.path, Path::new(CA_FILE));
        assert_eq!(b.warning, None);
        assert!(fs.writes.borrow().is_empty());
    }

    #[test]
    fn combines_user_bundle_with_ca_and_reuses_content_hash_path() {
        let fs = MemoryFs::new(&[(CA_FILE, CA_PEM), ("/etc/corp.pem", CORPORATE_PEM)]);
        let bundle = resolve_trust_bundle(
            Path::new(CA_FILE),
            Path::new(BUNDLES_DIR),
            "NODE_EXTRA_CA_CERTS",
            Some("/etc/corp.pem"),
            &fs,
        )
        .unwrap();
        assert!(bundle.warning.is_none());
        assert!(bundle.path.starts_with(BUNDLES_DIR));
        let combined = fs.files.borrow().get(&bundle.path).cloned().unwrap();
        assert!(combined.contains(CORPORATE_PEM.trim()));
        assert!(combined.contains(CA_PEM.trim()));

        let again = resolve_trust_bundle(
            Path::new(CA_FILE),
            Path::new(BUNDLES_DIR),
            "NODE_EXTRA_CA_CERTS",
            Some("/etc/corp.pem"),
            &fs,
        )
        .unwrap();
        assert_eq!(again.path, bundle.path);
        assert_eq!(fs.writes.borrow().len(), 1);
    }

    #[test]
    fn reuses_inherited_bundle_that_already_trusts_ca() {
        let combined = format!("{CORPORATE_PEM}{CA_PEM}");
        let fs = MemoryFs::new(&[(CA_FILE, CA_PEM), ("/bundles/x.pem", &combined)]);
        let a = resolve_trust_bundle(
            Path::new(CA_FILE),
            Path::new(BUNDLES_DIR),
            "NODE_EXTRA_CA_CERTS",
            Some("/bundles/x.pem"),
            &fs,
        )
        .unwrap();
        assert_eq!(a.path, Path::new("/bundles/x.pem"));
        assert_eq!(a.warning, None);

        let b = resolve_trust_bundle(
            Path::new(CA_FILE),
            Path::new(BUNDLES_DIR),
            "NODE_EXTRA_CA_CERTS",
            Some(CA_FILE),
            &fs,
        )
        .unwrap();
        assert_eq!(b.path, Path::new(CA_FILE));
        assert!(fs.writes.borrow().is_empty());
    }

    #[test]
    fn falls_back_with_warning_naming_variable_when_inherited_unreadable() {
        let fs = MemoryFs::new(&[(CA_FILE, CA_PEM)]);
        let a = resolve_trust_bundle(
            Path::new(CA_FILE),
            Path::new(BUNDLES_DIR),
            "NODE_EXTRA_CA_CERTS",
            Some("/missing.pem"),
            &fs,
        )
        .unwrap();
        assert_eq!(a.path, Path::new(CA_FILE));
        assert!(
            a.warning
                .as_deref()
                .is_some_and(|w| w.contains("NODE_EXTRA_CA_CERTS names /missing.pem"))
        );

        let b = resolve_trust_bundle(
            Path::new(CA_FILE),
            Path::new(BUNDLES_DIR),
            "HEADROOM_CA_BUNDLE",
            Some("/missing.pem"),
            &fs,
        )
        .unwrap();
        assert!(
            b.warning
                .as_deref()
                .is_some_and(|w| w.contains("HEADROOM_CA_BUNDLE names /missing.pem"))
        );
    }
}
