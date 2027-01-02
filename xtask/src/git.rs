//! Finding the repository and running git in it.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::TaskError;

/// The repository root: the nearest directory above this crate that holds `.git`, so it is found wherever the workspace sits in the repository.
pub fn root() -> Result<PathBuf, TaskError> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .ancestors()
        .find(|directory| directory.join(".git").exists())
        .map(Path::to_path_buf)
        .ok_or_else(|| TaskError::Build(format!("{} is in no git repository", manifest.display())))
}

/// The standard output of `git <arguments>` run at `root`, or the failure with git's own message. A hook's environment is left in place, so a query sees the index git is committing.
pub fn output(root: &Path, arguments: &[&str]) -> Result<String, TaskError> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(root)
        .output()
        .map_err(|source| TaskError::Io {
            path: PathBuf::from("git"),
            source,
        })?;
    if !output.status.success() {
        return Err(TaskError::Build(format!(
            "git {}: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The lines of [`output`] that are not empty.
pub fn lines(root: &Path, arguments: &[&str]) -> Result<Vec<String>, TaskError> {
    Ok(output(root, arguments)?
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Removes the variables that bind git to one repository, which git sets for a hook. Without this a test that runs git in its own temporary directory reads and writes the repository being committed.
pub fn detach(command: &mut Command) -> Result<&mut Command, TaskError> {
    for name in lines(&root()?, &["rev-parse", "--local-env-vars"])? {
        command.env_remove(name);
    }
    Ok(command)
}

#[cfg(test)]
pub mod testing {
    //! A throwaway repository for tests.

    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// An empty directory under the system's temporary directory, removed when dropped.
    pub struct Scratch(pub PathBuf);

    impl Scratch {
        pub fn new(name: &str) -> Self {
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "agent-shim-xtask-{name}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        /// A scratch directory that is a repository on `main` with an identity of its own.
        pub fn repository(name: &str) -> Self {
            let scratch = Self::new(name);
            run(&scratch.0, &["init", "-q", "-b", "main"]);
            run(&scratch.0, &["config", "user.name", "Test"]);
            run(&scratch.0, &["config", "user.email", "test@example.com"]);
            run(&scratch.0, &["config", "core.hooksPath", "/dev/null"]);
            scratch
        }

        pub fn write(&self, path: &str, contents: &str) {
            let target = self.0.join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, contents).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs git in a throwaway repository without the configuration of the person or the host, whose hooks would judge the test's commits.
    pub fn run(root: &Path, arguments: &[&str]) {
        let mut command = Command::new("git");
        command
            .args(arguments)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        let status = super::detach(&mut command).unwrap().status().unwrap();
        assert!(status.success(), "git {}", arguments.join(" "));
    }
}
