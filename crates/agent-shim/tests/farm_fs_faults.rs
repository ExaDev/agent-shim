//! The launcher's file port against a real filesystem: what it answers with none, and what it reports.
#![cfg(unix)]

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use agent_shim::launcher::real_ports::RealFarmFs;
use agent_shim_core::launcher_core::farm::FarmFs;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("agent-shim-farm-fs-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn what_is_missing_is_none_and_what_is_refused_is_reported() {
    let dir = TempDir::new("answers");
    let fs = RealFarmFs::new();
    let at = |name: &str| text(&dir.path().join(name));

    assert_eq!(fs.read_file_utf8(&at("none")), Ok(None));
    assert_eq!(fs.lstat(&at("none")), Ok(None));
    assert_eq!(fs.hash_file(&at("none")), Ok(None));
    assert_eq!(fs.readdir(&at("none")), Ok(Vec::new()));
    assert_eq!(fs.resolves(&at("none")), Ok(false));
    assert_eq!(fs.remove_recursive(&at("none")), Ok(()));

    assert_eq!(
        fs.read_file_utf8(&text(dir.path())).unwrap_err().message,
        "EISDIR: illegal operation on a directory, read"
    );
    assert_eq!(fs.hash_file(&text(dir.path())), Ok(None));

    std::fs::write(at("file"), b"a\xffb").unwrap();
    assert_eq!(
        fs.read_file_utf8(&at("file")),
        Ok(Some("a\u{fffd}b".to_owned()))
    );
    assert_eq!(fs.readdir(&at("file")), Ok(Vec::new()));
    let through = at("file/below");
    assert_eq!(
        fs.lstat(&through).unwrap_err().message,
        format!("ENOTDIR: not a directory, lstat '{through}'")
    );
    assert_eq!(fs.write_file_exclusive(&at("file"), "x"), Ok(false));
    assert!(fs.mkdirp(&through).is_err());
    assert!(fs.write_file_utf8(&through, "x").is_err());
    assert!(fs.symlink("target", &at("file")).is_err());
    assert_eq!(
        fs.rename(&at("none"), &at("to")).unwrap_err().message,
        format!(
            "ENOENT: no such file or directory, rename '{}' -> '{}'",
            at("none"),
            at("to")
        )
    );

    symlink("loop", at("loop")).unwrap();
    assert_eq!(fs.resolves(&at("loop")).unwrap_err().code, Some("ELOOP"));
}

#[test]
fn a_file_its_owner_may_not_read_is_not_missing() {
    let dir = TempDir::new("private");
    let file = dir.path().join("private");
    std::fs::write(&file, "text").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_ok() {
        // Running as root, whom no mode refuses.
        return;
    }
    let path = text(&file);

    assert_eq!(
        RealFarmFs::new().read_file_utf8(&path).unwrap_err().message,
        format!("EACCES: permission denied, open '{path}'")
    );
    assert!(RealFarmFs::new().hash_file(&path).is_err());
}
