//! Farm filesystem abstraction, pure in-memory test double, farm resync state machine,
//! interrupted swap recovery, conflict resolution, and dangling link discovery.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::ErrorKind;

use serde_json::{Map, Value, json};

use crate::classify::classify_entries;
use crate::identity_records::{IDENTITY_FILE, is_resync_farm_of};
use crate::legacy::LEGACY_FARM_MANIFEST_FILENAME;
use crate::numbers::js_number_string;
use crate::path_join::{dirname, join_path};
use crate::resolve::decide::{EntryFact, EntryFacts};
use crate::resolve::flatten::flatten_layers;
use crate::resolve::pipeline::{ResolveDecisionsInput, ResolvedState, resolve_decisions};
use crate::resolve::plan::{FarmPlan, FarmPlanEntry};
use crate::resolve::reconcile::{ListingEntry, ListingKind, ReconcileAction, plan_reconciliation};
use crate::resolve::types::{Diagnostic, Severity};
use crate::resolve::walk::{CascadeInput, assemble_cascade};
use crate::resolve::walk_policy::{DescendPolicy, descend_policy};
use crate::runtime_shapes::farm_manifest_result;
use crate::sha256::{hex, sha256};
use crate::statusline_settings::SettingsError;
use crate::system_fault::SystemFault;

use super::lock::{AcquireIdentityLockParams, IdentityLockError, acquire_identity_lock};

/// Manifest file written at a farm's root recording built links and materialised directories.
pub const FARM_MANIFEST_FILENAME: &str = ".agent-shim-farm.json";

/// Node kind observed without following symlinks (`lstat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FarmNodeKind {
    Dir,
    File,
    Symlink,
}

/// Metadata returned by [`FarmFs::lstat`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FarmStat {
    pub kind: FarmNodeKind,
    pub mtime_ms: f64,
    pub size_bytes: f64,
}

/// Abstract OS-free filesystem interface for farm builders, resync locks, launch records, and conflict resolution.
///
/// Every method returns the system's fault when it could not do what it says: only what a method names as an answer of its own (a path with nothing at it, a file that already exists) is not a fault.
pub trait FarmFs {
    /// The entry at `path` itself, or none when nothing is there.
    fn lstat(&self, path: &str) -> Result<Option<FarmStat>, SystemFault>;
    /// Whether `path` leads to something once every symlink along it is followed; a loop or a refusal is a fault.
    fn resolves(&self, path: &str) -> Result<bool, SystemFault>;
    /// The names in a directory, or none when it is missing or is not a directory.
    fn readdir(&self, path: &str) -> Result<Vec<String>, SystemFault>;
    fn mkdirp(&self, path: &str) -> Result<(), SystemFault>;
    fn symlink(&self, target: &str, link_path: &str) -> Result<(), SystemFault>;
    fn rename(&self, from: &str, to: &str) -> Result<(), SystemFault>;
    /// Removes a path and everything beneath it; one that is missing is no fault.
    fn remove_recursive(&self, path: &str) -> Result<(), SystemFault>;
    fn copy_recursive(&self, from: &str, to: &str) -> Result<(), SystemFault>;
    /// A file's text, or none when it does not exist.
    fn read_file_utf8(&self, path: &str) -> Result<Option<String>, SystemFault>;
    fn write_file_utf8(&self, path: &str, contents: &str) -> Result<(), SystemFault>;
    fn mkdir_private(&self, path: &str) -> Result<(), SystemFault>;
    fn write_file_private(
        &self,
        path: &str,
        contents: &str,
        durable: bool,
    ) -> Result<(), SystemFault>;
    fn append_file_private(&self, path: &str, contents: &str) -> Result<(), SystemFault>;
    /// Creates a file, answering `false` when something is already there.
    fn write_file_exclusive(&self, path: &str, contents: &str) -> Result<bool, SystemFault>;
    /// The hash of a file's contents, or none when it is missing or is a directory.
    fn hash_file(&self, path: &str) -> Result<Option<String>, SystemFault>;
}

#[derive(Clone, Debug)]
struct MemFileEntry {
    contents: String,
    mtime_ms: f64,
}

#[derive(Clone, Debug)]
struct MemSymlinkEntry {
    target: String,
    mtime_ms: f64,
}

#[derive(Default)]
struct MemoryFarmState {
    dirs: BTreeMap<String, f64>,
    files: BTreeMap<String, MemFileEntry>,
    symlinks: BTreeMap<String, MemSymlinkEntry>,
    clock_ms: f64,
    faults: BTreeMap<(String, String), ErrorKind>,
}

/// Pure OS-free in-memory [`FarmFs`] implementation for deterministic unit & conformance tests.
pub struct MemoryFarmFs {
    state: RefCell<MemoryFarmState>,
}

impl Default for MemoryFarmFs {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryFarmFs {
    #[must_use]
    pub fn new() -> Self {
        let mut dirs = BTreeMap::new();
        dirs.insert("/".to_owned(), 0.0);
        Self {
            state: RefCell::new(MemoryFarmState {
                dirs,
                files: BTreeMap::new(),
                symlinks: BTreeMap::new(),
                clock_ms: 1.0,
                faults: BTreeMap::new(),
            }),
        }
    }

    /// Sets the virtual mtime assigned to newly created/modified entries.
    pub fn set_clock_ms(&self, ms: f64) {
        self.state.borrow_mut().clock_ms = ms;
    }

    /// Makes every later `call` (Node's name for it, such as `open`) on `path` fail with `kind`.
    pub fn refuse(&self, call: &str, path: &str, kind: ErrorKind) {
        self.state
            .borrow_mut()
            .faults
            .insert((call.to_owned(), path.to_owned()), kind);
    }

    fn allowed(&self, call: &str, path: &str) -> Result<(), SystemFault> {
        match self
            .state
            .borrow()
            .faults
            .get(&(call.to_owned(), path.to_owned()))
        {
            Some(kind) => Err(SystemFault::of(&(*kind).into(), call, path)),
            None => Ok(()),
        }
    }

    /// Where `path` leads, a loop of symlinks being the one thing it cannot be followed through.
    fn resolve(
        state: &MemoryFarmState,
        call: &str,
        path: &str,
        follow_last: bool,
    ) -> Result<String, SystemFault> {
        Self::resolve_path(state, path, follow_last)
            .ok_or_else(|| SystemFault::of(&std::io::Error::other("ELOOP"), call, path))
    }

    fn clean(path: &str) -> String {
        let rooted = path.starts_with('/');
        let mut stack: Vec<&str> = Vec::new();
        for seg in path.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    stack.pop();
                }
                s => stack.push(s),
            }
        }
        if stack.is_empty() {
            if rooted {
                "/".to_owned()
            } else {
                ".".to_owned()
            }
        } else if rooted {
            format!("/{}", stack.join("/"))
        } else {
            stack.join("/")
        }
    }

    fn ensure_dirs_in(state: &mut MemoryFarmState, dir: &str) {
        let cleaned = Self::clean(dir);
        if cleaned == "/" {
            state.dirs.entry("/".to_owned()).or_insert(state.clock_ms);
            return;
        }
        let mut acc = if cleaned.starts_with('/') {
            state.dirs.entry("/".to_owned()).or_insert(state.clock_ms);
            String::new()
        } else {
            String::new()
        };
        for seg in cleaned.split('/').filter(|s| !s.is_empty()) {
            acc.push('/');
            acc.push_str(seg);
            let key = if cleaned.starts_with('/') {
                acc.clone()
            } else {
                acc.trim_start_matches('/').to_owned()
            };
            state.dirs.entry(key).or_insert(state.clock_ms);
        }
    }

    fn resolve_target(link_path: &str, target: &str) -> String {
        if target.starts_with('/') {
            Self::clean(target)
        } else {
            let parent = dirname(link_path);
            if parent == "/" || parent.is_empty() {
                Self::clean(&format!("/{target}"))
            } else {
                Self::clean(&format!("{parent}/{target}"))
            }
        }
    }

    fn resolve_path(state: &MemoryFarmState, path: &str, follow_last: bool) -> Option<String> {
        let cleaned = Self::clean(path);
        if cleaned == "/" {
            return Some("/".to_owned());
        }
        let mut parts: Vec<String> = cleaned
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let mut cur = if cleaned.starts_with('/') {
            "/".to_owned()
        } else {
            String::new()
        };
        let mut idx = 0usize;
        let mut hops = 0usize;
        while idx < parts.len() {
            let next = if cur == "/" || cur.is_empty() {
                if cur == "/" {
                    format!("/{}", parts[idx])
                } else {
                    parts[idx].clone()
                }
            } else {
                format!("{cur}/{}", parts[idx])
            };
            let is_last = idx + 1 == parts.len();
            if let Some(link) = state.symlinks.get(&next)
                && (!is_last || follow_last)
            {
                hops += 1;
                if hops > 40 {
                    return None;
                }
                let resolved = Self::resolve_target(&next, &link.target);
                let mut rest: Vec<String> = resolved
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                rest.extend(parts.drain(idx + 1..));
                parts = rest;
                cur = if resolved.starts_with('/') {
                    "/".to_owned()
                } else {
                    String::new()
                };
                idx = 0;
                continue;
            }
            cur = next;
            idx += 1;
        }
        Some(cur)
    }

    fn direct_lstat(state: &MemoryFarmState, path: &str) -> Option<FarmStat> {
        let resolved = Self::resolve_path(state, path, false)?;
        if let Some(f) = state.files.get(&resolved) {
            return Some(FarmStat {
                kind: FarmNodeKind::File,
                mtime_ms: f.mtime_ms,
                #[allow(clippy::cast_precision_loss)]
                size_bytes: f.contents.len() as f64,
            });
        }
        if let Some(l) = state.symlinks.get(&resolved) {
            return Some(FarmStat {
                kind: FarmNodeKind::Symlink,
                mtime_ms: l.mtime_ms,
                #[allow(clippy::cast_precision_loss)]
                size_bytes: l.target.len() as f64,
            });
        }
        state.dirs.get(&resolved).map(|&mtime_ms| FarmStat {
            kind: FarmNodeKind::Dir,
            mtime_ms,
            size_bytes: 0.0,
        })
    }

    fn remove_subtree(state: &mut MemoryFarmState, root: &str) {
        let prefix = if root == "/" {
            "/".to_owned()
        } else {
            format!("{root}/")
        };
        let matches = |k: &str| k == root || k.starts_with(&prefix);
        let dir_keys: Vec<String> = state.dirs.keys().filter(|k| matches(k)).cloned().collect();
        for k in dir_keys {
            state.dirs.remove(&k);
        }
        let file_keys: Vec<String> = state.files.keys().filter(|k| matches(k)).cloned().collect();
        for k in file_keys {
            state.files.remove(&k);
        }
        let sym_keys: Vec<String> = state
            .symlinks
            .keys()
            .filter(|k| matches(k))
            .cloned()
            .collect();
        for k in sym_keys {
            state.symlinks.remove(&k);
        }
    }

    fn copy_subtree(state: &mut MemoryFarmState, src: &str, dst: &str) {
        if let Some(file) = state.files.get(src).cloned() {
            if let Some(parent) = dst
                .rsplit_once('/')
                .map(|(p, _)| p)
                .filter(|p| !p.is_empty())
            {
                Self::ensure_dirs_in(state, parent);
            }
            state.files.insert(dst.to_owned(), file);
            return;
        }
        if let Some(link) = state.symlinks.get(src).cloned() {
            if let Some(parent) = dst
                .rsplit_once('/')
                .map(|(p, _)| p)
                .filter(|p| !p.is_empty())
            {
                Self::ensure_dirs_in(state, parent);
            }
            state.symlinks.insert(dst.to_owned(), link);
            return;
        }
        if let Some(&mtime) = state.dirs.get(src) {
            Self::ensure_dirs_in(state, dst);
            state.dirs.insert(dst.to_owned(), mtime);
            let prefix = format!("{src}/");
            let file_children: Vec<(String, MemFileEntry)> = state
                .files
                .iter()
                .filter_map(|(k, v)| {
                    k.strip_prefix(&prefix)
                        .map(|rel| (rel.to_owned(), v.clone()))
                })
                .collect();
            let sym_children: Vec<(String, MemSymlinkEntry)> = state
                .symlinks
                .iter()
                .filter_map(|(k, v)| {
                    k.strip_prefix(&prefix)
                        .map(|rel| (rel.to_owned(), v.clone()))
                })
                .collect();
            let dir_children: Vec<(String, f64)> = state
                .dirs
                .iter()
                .filter_map(|(k, v)| k.strip_prefix(&prefix).map(|rel| (rel.to_owned(), *v)))
                .collect();
            for (rel, m) in dir_children {
                let target_dir = join_path(dst, &rel);
                Self::ensure_dirs_in(state, &target_dir);
                state.dirs.insert(target_dir, m);
            }
            for (rel, f) in file_children {
                state.files.insert(join_path(dst, &rel), f);
            }
            for (rel, l) in sym_children {
                state.symlinks.insert(join_path(dst, &rel), l);
            }
        }
    }
}

impl FarmFs for MemoryFarmFs {
    fn lstat(&self, path: &str) -> Result<Option<FarmStat>, SystemFault> {
        self.allowed("lstat", path)?;
        Ok(Self::direct_lstat(&self.state.borrow(), path))
    }

    fn resolves(&self, path: &str) -> Result<bool, SystemFault> {
        self.allowed("stat", path)?;
        let state = self.state.borrow();
        let resolved = Self::resolve(&state, "stat", path, true)?;
        Ok(state.files.contains_key(&resolved) || state.dirs.contains_key(&resolved))
    }

    fn readdir(&self, path: &str) -> Result<Vec<String>, SystemFault> {
        self.allowed("scandir", path)?;
        let state = self.state.borrow();
        let resolved = Self::resolve(&state, "scandir", path, true)?;
        if !state.dirs.contains_key(&resolved) {
            return Ok(Vec::new());
        }
        let prefix = if resolved == "/" {
            "/".to_owned()
        } else {
            format!("{resolved}/")
        };
        let mut names = BTreeSet::new();
        for key in state
            .files
            .keys()
            .chain(state.dirs.keys())
            .chain(state.symlinks.keys())
        {
            if let Some(rest) = key.strip_prefix(&prefix)
                && !rest.is_empty()
                && !rest.contains('/')
            {
                names.insert(rest.to_owned());
            }
        }
        Ok(names.into_iter().collect())
    }

    fn mkdirp(&self, path: &str) -> Result<(), SystemFault> {
        self.allowed("mkdir", path)?;
        let mut state = self.state.borrow_mut();
        Self::ensure_dirs_in(&mut state, path);
        Ok(())
    }

    fn symlink(&self, target: &str, link_path: &str) -> Result<(), SystemFault> {
        self.allowed("symlink", link_path)?;
        let mut state = self.state.borrow_mut();
        let resolved = Self::resolve(&state, "symlink", link_path, false)?;
        let parent = dirname(&resolved);
        if !parent.is_empty() {
            Self::ensure_dirs_in(&mut state, &parent);
        }
        let mtime_ms = state.clock_ms;
        state.files.remove(&resolved);
        state.dirs.remove(&resolved);
        state.symlinks.insert(
            resolved,
            MemSymlinkEntry {
                target: target.to_owned(),
                mtime_ms,
            },
        );
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<(), SystemFault> {
        self.allowed("rename", from)?;
        let mut state = self.state.borrow_mut();
        let src = Self::resolve(&state, "rename", from, false)?;
        let dst = Self::resolve(&state, "rename", to, false)?;
        if Self::direct_lstat(&state, from).is_none() {
            return Err(SystemFault::between(
                &ErrorKind::NotFound.into(),
                "rename",
                from,
                to,
            ));
        }
        if src == dst {
            return Ok(());
        }
        Self::remove_subtree(&mut state, &dst);
        Self::copy_subtree(&mut state, &src, &dst);
        Self::remove_subtree(&mut state, &src);
        Ok(())
    }

    fn remove_recursive(&self, path: &str) -> Result<(), SystemFault> {
        self.allowed("rm", path)?;
        let mut state = self.state.borrow_mut();
        let resolved = Self::resolve(&state, "rm", path, false)?;
        Self::remove_subtree(&mut state, &resolved);
        Ok(())
    }

    fn copy_recursive(&self, from: &str, to: &str) -> Result<(), SystemFault> {
        self.allowed("cp", from)?;
        let mut state = self.state.borrow_mut();
        let src = Self::resolve(&state, "cp", from, false)?;
        let dst = Self::resolve(&state, "cp", to, false)?;
        if Self::direct_lstat(&state, from).is_none() {
            return Err(SystemFault::of(&ErrorKind::NotFound.into(), "lstat", from));
        }
        Self::remove_subtree(&mut state, &dst);
        Self::copy_subtree(&mut state, &src, &dst);
        Ok(())
    }

    fn read_file_utf8(&self, path: &str) -> Result<Option<String>, SystemFault> {
        self.allowed("open", path)?;
        let state = self.state.borrow();
        let resolved = Self::resolve(&state, "open", path, true)?;
        Ok(state.files.get(&resolved).map(|f| f.contents.clone()))
    }

    fn write_file_utf8(&self, path: &str, contents: &str) -> Result<(), SystemFault> {
        self.allowed("open", path)?;
        let mut state = self.state.borrow_mut();
        let resolved = Self::resolve(&state, "open", path, true)?;
        let parent = dirname(&resolved);
        if !parent.is_empty() {
            Self::ensure_dirs_in(&mut state, &parent);
        }
        let mtime_ms = state.clock_ms;
        state.files.insert(
            resolved,
            MemFileEntry {
                contents: contents.to_owned(),
                mtime_ms,
            },
        );
        Ok(())
    }

    fn mkdir_private(&self, path: &str) -> Result<(), SystemFault> {
        self.mkdirp(path)
    }

    fn write_file_private(
        &self,
        path: &str,
        contents: &str,
        _durable: bool,
    ) -> Result<(), SystemFault> {
        self.write_file_utf8(path, contents)
    }

    fn append_file_private(&self, path: &str, contents: &str) -> Result<(), SystemFault> {
        let existing = self.read_file_utf8(path)?.unwrap_or_default();
        self.write_file_utf8(path, &format!("{existing}{contents}"))
    }

    fn write_file_exclusive(&self, path: &str, contents: &str) -> Result<bool, SystemFault> {
        self.allowed("open", path)?;
        let mut state = self.state.borrow_mut();
        let cleaned = Self::clean(path);
        if state.files.contains_key(&cleaned)
            || state.dirs.contains_key(&cleaned)
            || state.symlinks.contains_key(&cleaned)
        {
            return Ok(false);
        }
        let parent = dirname(&cleaned);
        if !parent.is_empty() {
            Self::ensure_dirs_in(&mut state, &parent);
        }
        let mtime_ms = state.clock_ms;
        state.files.insert(
            cleaned,
            MemFileEntry {
                contents: contents.to_owned(),
                mtime_ms,
            },
        );
        Ok(true)
    }

    fn hash_file(&self, path: &str) -> Result<Option<String>, SystemFault> {
        self.allowed("open", path)?;
        let state = self.state.borrow();
        let resolved = Self::resolve(&state, "open", path, true)?;
        Ok(state
            .files
            .get(&resolved)
            .map(|file| hex(&sha256(file.contents.as_bytes()))))
    }
}

/// Recorded symlink inside a materialized `~/.claude` farm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FarmManifestLink {
    pub rel: String,
    pub target: String,
}

/// Manifest stored at `<farm_root>/.agent-shim-farm.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct FarmManifestData {
    pub version: u64,
    pub built_at_ms: f64,
    pub identity: String,
    pub config_profile: Option<String>,
    pub cwd: String,
    pub claude_home: String,
    pub materialised: Vec<String>,
    pub links: Vec<FarmManifestLink>,
}

impl FarmManifestData {
    /// Serializes manifest to JSON matching `FarmManifest`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("version".to_owned(), Value::Number(self.version.into()));
        obj.insert("builtAtMs".to_owned(), json!(self.built_at_ms));
        obj.insert("identity".to_owned(), Value::String(self.identity.clone()));
        if let Some(ref prof) = self.config_profile {
            obj.insert("configProfile".to_owned(), Value::String(prof.clone()));
        }
        obj.insert("cwd".to_owned(), Value::String(self.cwd.clone()));
        obj.insert(
            "claudeHome".to_owned(),
            Value::String(self.claude_home.clone()),
        );
        obj.insert(
            "materialised".to_owned(),
            Value::Array(
                self.materialised
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        obj.insert(
            "links".to_owned(),
            Value::Array(
                self.links
                    .iter()
                    .map(|l| json!({ "rel": l.rel, "target": l.target }))
                    .collect(),
            ),
        );
        Value::Object(obj)
    }
}

/// Validates and decodes raw JSON as [`FarmManifestData`] using the canonical `FarmManifest` shape.
#[must_use]
pub fn parse_farm_manifest(raw: &str) -> Option<FarmManifestData> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let validated = farm_manifest_result(&val).ok()?;
    let obj = validated.as_object()?;
    let version = obj.get("version")?.as_u64()?;
    let built_at_ms = obj.get("builtAtMs")?.as_f64()?;
    let identity = obj.get("identity")?.as_str()?.to_owned();
    let config_profile = obj
        .get("configProfile")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cwd = obj.get("cwd")?.as_str()?.to_owned();
    let claude_home = obj.get("claudeHome")?.as_str()?.to_owned();
    let materialised = obj
        .get("materialised")?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()?;
    let links = obj
        .get("links")?
        .as_array()?
        .iter()
        .map(|v| {
            let l = v.as_object()?;
            Some(FarmManifestLink {
                rel: l.get("rel")?.as_str()?.to_owned(),
                target: l.get("target")?.as_str()?.to_owned(),
            })
        })
        .collect::<Option<Vec<FarmManifestLink>>>()?;
    Some(FarmManifestData {
        version,
        built_at_ms,
        identity,
        config_profile,
        cwd,
        claude_home,
        materialised,
        links,
    })
}

/// Rewrites a manifest's `identity` field while validating it, or returns `None` when unparseable.
#[must_use]
pub fn manifest_with_identity(raw: &str, identity: &str) -> Option<String> {
    let mut parsed = parse_farm_manifest(raw)?;
    parsed.identity = identity.to_owned();
    Some(crate::config_store::format_json_pretty(&parsed.to_json()))
}

/// Reads and validates `<farm_root>/.agent-shim-farm.json` (falling back to `.claude-use-farm.json`); one that is missing or is not a manifest is none.
///
/// # Errors
///
/// Returns the fault of a manifest that cannot be read.
pub fn read_farm_manifest(
    fs: &dyn FarmFs,
    farm_root: &str,
) -> Result<Option<FarmManifestData>, SystemFault> {
    let raw = match fs.read_file_utf8(&join_path(farm_root, FARM_MANIFEST_FILENAME))? {
        Some(raw) => Some(raw),
        None => fs.read_file_utf8(&join_path(farm_root, LEGACY_FARM_MANIFEST_FILENAME))?,
    };
    Ok(raw.as_deref().and_then(parse_farm_manifest))
}

/// Dangling symlink discovered inside a farm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DanglingFarmLink {
    pub rel: String,
    pub target: Option<String>,
}

/// Lists symlinks inside `farm_root` that do not resolve, in path order, read-only.
///
/// # Errors
///
/// Returns the fault of a path that cannot be read.
pub fn dangling_farm_links(
    fs: &dyn FarmFs,
    farm_root: &str,
) -> Result<Vec<DanglingFarmLink>, SystemFault> {
    let manifest = read_farm_manifest(fs, farm_root)?;
    let recorded: BTreeMap<String, String> = manifest
        .as_ref()
        .map(|m| {
            m.links
                .iter()
                .map(|l| (l.rel.clone(), l.target.clone()))
                .collect()
        })
        .unwrap_or_default();
    let materialised: BTreeSet<String> = manifest
        .as_ref()
        .map(|m| m.materialised.iter().cloned().collect())
        .unwrap_or_default();
    let mut candidates: BTreeSet<String> = recorded.keys().cloned().collect();

    fn walk(
        fs: &dyn FarmFs,
        farm_root: &str,
        materialised: &BTreeSet<String>,
        candidates: &mut BTreeSet<String>,
        rel: &str,
    ) -> Result<(), SystemFault> {
        let Some(stat) = fs.lstat(&join_path(farm_root, rel))? else {
            return Ok(());
        };
        if stat.kind == FarmNodeKind::Symlink {
            candidates.insert(rel.to_owned());
        } else if stat.kind == FarmNodeKind::Dir && materialised.contains(rel) {
            for name in fs.readdir(&join_path(farm_root, rel))? {
                walk(
                    fs,
                    farm_root,
                    materialised,
                    candidates,
                    &format!("{rel}/{name}"),
                )?;
            }
        }
        Ok(())
    }

    for name in fs.readdir(farm_root)? {
        if name != FARM_MANIFEST_FILENAME && name != LEGACY_FARM_MANIFEST_FILENAME {
            walk(fs, farm_root, &materialised, &mut candidates, &name)?;
        }
    }

    let mut dangling = Vec::new();
    for rel in candidates {
        let abs = join_path(farm_root, &rel);
        if fs
            .lstat(&abs)?
            .is_some_and(|stat| stat.kind == FarmNodeKind::Symlink)
            && !fs.resolves(&abs)?
        {
            let target = recorded.get(&rel).cloned();
            dangling.push(DanglingFarmLink { rel, target });
        }
    }
    Ok(dangling)
}

/// Inputs to [`build_entry_facts`].
pub struct BuildEntryFactsParams<'a> {
    pub fs: &'a dyn FarmFs,
    pub claude_home: &'a str,
    pub home: &'a str,
    pub now_ms: f64,
    pub env: &'a BTreeMap<String, String>,
    pub branch: Option<String>,
    pub branch_detached: Option<bool>,
    pub descend: &'a DescendPolicy,
}

/// Walks `claude_home` without following symlinks and builds [`EntryFacts`] with subtree aggregates.
///
/// # Errors
///
/// Returns the fault of a path that cannot be read.
pub fn build_entry_facts(params: &BuildEntryFactsParams<'_>) -> Result<EntryFacts, SystemFault> {
    let mut entries: Vec<(String, EntryFact)> = Vec::new();

    fn visit(
        params: &BuildEntryFactsParams<'_>,
        entries: &mut Vec<(String, EntryFact)>,
        rel: &str,
    ) -> Result<Option<(f64, f64)>, SystemFault> {
        let abs = join_path(params.claude_home, rel);
        let Some(stat) = params.fs.lstat(&abs)? else {
            return Ok(None);
        };
        let is_directory = stat.kind == FarmNodeKind::Dir;
        let is_symlink = stat.kind == FarmNodeKind::Symlink;
        let is_dangling = is_symlink && !params.fs.resolves(&abs)?;

        let mut latest_mtime_ms = stat.mtime_ms;
        let mut total_size_bytes = stat.size_bytes;

        if is_directory && params.descend.enters(rel) {
            let mut children = params.fs.readdir(&abs)?;
            children.sort();
            for name in children {
                let child_rel = format!("{rel}/{name}");
                if let Some((cm, cs)) = visit(params, entries, &child_rel)? {
                    if cm > latest_mtime_ms {
                        latest_mtime_ms = cm;
                    }
                    total_size_bytes += cs;
                }
            }
        }

        let value = json!({
            "relPath": rel,
            "isDirectory": is_directory,
            "isSymlink": is_symlink,
            "isDanglingSymlink": is_dangling,
            "mtimeMs": stat.mtime_ms,
            "latestMtimeMs": latest_mtime_ms,
            "sizeBytes": stat.size_bytes,
            "totalSizeBytes": total_size_bytes,
        });
        entries.push((
            rel.to_owned(),
            EntryFact {
                latest_mtime_ms,
                total_size_bytes,
                value,
            },
        ));
        Ok(Some((latest_mtime_ms, total_size_bytes)))
    }

    let mut top = params.fs.readdir(params.claude_home)?;
    top.sort();
    for name in top {
        visit(params, &mut entries, &name)?;
    }

    Ok(EntryFacts {
        now_ms: params.now_ms,
        home: params.home.to_owned(),
        branch: params.branch.clone(),
        branch_detached: params.branch_detached,
        env: params
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        entries,
    })
}

fn list_subtree(fs: &dyn FarmFs, root: &str, rel: &str) -> Result<Vec<ListingEntry>, SystemFault> {
    let abs = join_path(root, rel);
    let Some(stat) = fs.lstat(&abs)? else {
        return Ok(Vec::new());
    };
    Ok(match stat.kind {
        FarmNodeKind::Symlink => vec![ListingEntry {
            rel: rel.to_owned(),
            kind: ListingKind::Symlink,
            content_hash: None,
        }],
        FarmNodeKind::Dir => {
            let mut out = vec![ListingEntry {
                rel: rel.to_owned(),
                kind: ListingKind::Directory,
                content_hash: None,
            }];
            let mut children = fs.readdir(&abs)?;
            children.sort();
            for name in children {
                out.extend(list_subtree(fs, root, &format!("{rel}/{name}"))?);
            }
            out
        }
        FarmNodeKind::File => vec![ListingEntry {
            rel: rel.to_owned(),
            kind: ListingKind::File,
            content_hash: fs.hash_file(&abs)?,
        }],
    })
}

fn top_level_scope_roots(roots: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = roots.to_vec();
    unique.sort();
    unique.dedup();
    let mut kept: Vec<String> = Vec::new();
    for root in unique {
        if kept
            .iter()
            .any(|existing| root == *existing || root.starts_with(&format!("{existing}/")))
        {
            continue;
        }
        kept.push(root);
    }
    kept
}

fn reconciliation_scope(
    fs: &dyn FarmFs,
    farm_root: &str,
    manifest: Option<&FarmManifestData>,
) -> Result<Vec<String>, SystemFault> {
    if let Some(m) = manifest {
        return Ok(top_level_scope_roots(&m.materialised));
    }
    let mut out = Vec::new();
    for name in fs.readdir(farm_root)? {
        if name != FARM_MANIFEST_FILENAME
            && name != LEGACY_FARM_MANIFEST_FILENAME
            && fs
                .lstat(&join_path(farm_root, &name))?
                .is_some_and(|stat| stat.kind == FarmNodeKind::Dir)
        {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

fn collect_farm_listing(
    fs: &dyn FarmFs,
    farm_root: &str,
    scope_roots: &[String],
) -> Result<Vec<ListingEntry>, SystemFault> {
    let mut out = Vec::new();
    for root in scope_roots {
        out.extend(list_subtree(fs, farm_root, root)?);
    }
    Ok(out)
}

fn collect_canonical_counterparts(
    fs: &dyn FarmFs,
    claude_home: &str,
    farm_listing: &[ListingEntry],
) -> Result<Vec<ListingEntry>, SystemFault> {
    let mut out = Vec::new();
    for entry in farm_listing {
        let abs = join_path(claude_home, &entry.rel);
        let Some(stat) = fs.lstat(&abs)? else {
            continue;
        };
        let kind = match stat.kind {
            FarmNodeKind::Dir => ListingKind::Directory,
            FarmNodeKind::File => ListingKind::File,
            FarmNodeKind::Symlink => ListingKind::Symlink,
        };
        let content_hash = if kind == ListingKind::File {
            fs.hash_file(&abs)?
        } else {
            None
        };
        out.push(ListingEntry {
            rel: entry.rel.clone(),
            kind,
            content_hash,
        });
    }
    Ok(out)
}

/// Classification defaults + optional overlay passed to [`carry_over`] and [`resync_farm`].
pub struct ClassificationPair<'a> {
    pub defaults: &'a Value,
    pub overlay: Option<&'a Value>,
}

/// Inputs to [`carry_over`].
pub struct CarryOverParams<'a> {
    pub fs: &'a dyn FarmFs,
    pub previous_root: &'a str,
    pub farm_root: &'a str,
    pub classification: Option<ClassificationPair<'a>>,
}

/// Outcome of carrying identity-local files from a superseded farm into the new farm.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CarryOverResult {
    pub carried: Vec<String>,
    pub auto_resolved: Vec<String>,
    pub collided: Vec<String>,
}

/// Moves identity-local state out of `previous_root` into `farm_root`, auto-discarding colliding `runtime` entries.
///
/// # Errors
///
/// Returns the fault that stopped it; what was carried before it stays carried.
pub fn carry_over(params: &CarryOverParams<'_>) -> Result<CarryOverResult, SystemFault> {
    let manifest = read_farm_manifest(params.fs, params.previous_root)?;
    let mut accounted: BTreeSet<String> = [
        FARM_MANIFEST_FILENAME.to_owned(),
        LEGACY_FARM_MANIFEST_FILENAME.to_owned(),
    ]
    .into_iter()
    .collect();
    if let Some(m) = manifest {
        for rel in &m.materialised {
            if let Some(head) = rel.split('/').next().filter(|s| !s.is_empty()) {
                accounted.insert(head.to_owned());
            }
        }
    }

    let mut result = CarryOverResult::default();
    let mut names = params.fs.readdir(params.previous_root)?;
    names.sort();
    for name in names {
        if accounted.contains(&name) {
            continue;
        }
        let prev_entry = join_path(params.previous_root, &name);
        let Some(stat) = params.fs.lstat(&prev_entry)? else {
            continue;
        };
        if stat.kind == FarmNodeKind::Symlink {
            continue;
        }
        let live_entry = join_path(params.farm_root, &name);
        if params.fs.lstat(&live_entry)?.is_some() {
            let category = params.classification.as_ref().and_then(|pair| {
                classify_entries(std::slice::from_ref(&name), pair.defaults, pair.overlay)
                    .category_of(&name)
            });
            if category == Some("runtime") {
                params.fs.remove_recursive(&prev_entry)?;
                result.auto_resolved.push(name);
            } else {
                result.collided.push(name);
            }
            continue;
        }
        params.fs.rename(&prev_entry, &live_entry)?;
        result.carried.push(name);
    }
    Ok(result)
}

fn build_scratch_tree(
    fs: &dyn FarmFs,
    scratch_root: &str,
    plan: &FarmPlan,
    manifest: &FarmManifestData,
) -> Result<(), SystemFault> {
    fs.mkdirp(scratch_root)?;
    for entry in &plan.entries {
        match entry {
            FarmPlanEntry::Link { rel, target } => {
                let abs = join_path(scratch_root, rel);
                let parent = dirname(&abs);
                if !parent.is_empty() {
                    fs.mkdirp(&parent)?;
                }
                fs.symlink(target, &abs)?;
            }
            FarmPlanEntry::Materialise { rel, .. } => {
                fs.mkdirp(&join_path(scratch_root, rel))?;
            }
            FarmPlanEntry::Omit { .. } => {}
        }
    }
    let manifest_text = crate::config_store::format_json_pretty(&manifest.to_json());
    fs.write_file_utf8(
        &join_path(scratch_root, FARM_MANIFEST_FILENAME),
        &manifest_text,
    )
}

struct SwapInResult {
    retained_previous: Option<String>,
    collided: Vec<String>,
}

fn swap_in(
    fs: &dyn FarmFs,
    farm_root: &str,
    scratch_root: &str,
    previous_root: &str,
    classification: Option<ClassificationPair<'_>>,
) -> Result<SwapInResult, SystemFault> {
    if fs.lstat(farm_root)?.is_none() {
        let parent = dirname(farm_root);
        if !parent.is_empty() {
            fs.mkdirp(&parent)?;
        }
        fs.rename(scratch_root, farm_root)?;
        return Ok(SwapInResult {
            retained_previous: None,
            collided: Vec::new(),
        });
    }

    fs.rename(farm_root, previous_root)?;
    fs.rename(scratch_root, farm_root)?;

    let carry = carry_over(&CarryOverParams {
        fs,
        previous_root,
        farm_root,
        classification,
    })?;
    Ok(if carry.collided.is_empty() {
        fs.remove_recursive(previous_root)?;
        SwapInResult {
            retained_previous: None,
            collided: Vec::new(),
        }
    } else {
        SwapInResult {
            retained_previous: Some(previous_root.to_owned()),
            collided: carry.collided,
        }
    })
}

/// What interrupted-swap recovery found and performed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryResult {
    pub removed_scratch: Vec<String>,
    pub restored_from: Option<String>,
    pub completed: Vec<String>,
    pub auto_resolved: Vec<String>,
    pub retained: Vec<String>,
    pub recovered: bool,
}

fn recover_interrupted_swap(
    fs: &dyn FarmFs,
    identities_dir: &str,
    identity: &str,
    farm_root: &str,
    classification: Option<ClassificationPair<'_>>,
) -> Result<RecoveryResult, SystemFault> {
    let mut names = fs.readdir(identities_dir)?;
    names.sort();

    let mut removed_scratch = Vec::new();
    for name in names
        .iter()
        .filter(|c| is_resync_farm_of(c, identity, "scratch"))
    {
        fs.remove_recursive(&join_path(identities_dir, name))?;
        removed_scratch.push(name.clone());
    }

    let mut previous: Vec<String> = names
        .into_iter()
        .filter(|c| is_resync_farm_of(c, identity, "previous"))
        .collect();
    let mut restored_from: Option<String> = None;
    let mut live = previous.first().cloned();
    for candidate in &previous {
        let file = join_path(&join_path(identities_dir, candidate), IDENTITY_FILE);
        if fs.lstat(&file)?.is_some() {
            live = Some(candidate.clone());
            break;
        }
    }
    if let Some(live_name) = live
        && fs.lstat(farm_root)?.is_none()
    {
        fs.rename(&join_path(identities_dir, &live_name), farm_root)?;
        restored_from = Some(live_name.clone());
        previous.retain(|c| c != &live_name);
    }

    let mut completed = Vec::new();
    let mut auto_resolved = Vec::new();
    let mut retained = Vec::new();
    for name in previous {
        let previous_root = join_path(identities_dir, &name);
        let res = carry_over(&CarryOverParams {
            fs,
            previous_root: &previous_root,
            farm_root,
            classification: classification.as_ref().map(|c| ClassificationPair {
                defaults: c.defaults,
                overlay: c.overlay,
            }),
        })?;
        auto_resolved.extend(res.auto_resolved);
        if res.collided.is_empty() {
            fs.remove_recursive(&previous_root)?;
            completed.push(name);
        } else {
            retained.push(previous_root);
        }
    }

    let recovered = !removed_scratch.is_empty()
        || restored_from.is_some()
        || !completed.is_empty()
        || !auto_resolved.is_empty()
        || !retained.is_empty();

    Ok(RecoveryResult {
        removed_scratch,
        restored_from,
        completed,
        auto_resolved,
        retained,
        recovered,
    })
}

/// Lock options forwarded into `acquire_identity_lock`.
#[derive(Clone, Copy)]
pub struct FarmLockOptions<'a> {
    pub pid: u32,
    pub token: &'a str,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub sleep: &'a dyn Fn(u64),
    pub stale_after_ms: Option<f64>,
    pub retry_delay_ms: Option<u64>,
    pub max_attempts: Option<usize>,
}

/// Inputs to [`recover_farm`].
pub struct RecoverFarmParams<'a> {
    pub fs: &'a dyn FarmFs,
    pub identities_dir: &'a str,
    pub identity: &'a str,
    pub now: &'a dyn Fn() -> f64,
    pub lock: FarmLockOptions<'a>,
    pub classification: Option<ClassificationPair<'a>>,
}

/// Runs [`recover_interrupted_swap`] under the identity's resync lock before `identity.json` is read.
///
/// # Errors
///
/// Returns [`IdentityLockError`] if the per-identity lock could not be acquired, or the fault that stopped the recovery.
pub fn recover_farm(params: &RecoverFarmParams<'_>) -> Result<RecoveryResult, IdentityLockError> {
    let farm_root = join_path(params.identities_dir, params.identity);
    let lock = acquire_identity_lock(&AcquireIdentityLockParams {
        identity: params.identity,
        dir: params.identities_dir,
        fs: params.fs,
        now_ms: params.now,
        pid: params.lock.pid,
        token: params.lock.token,
        is_running: params.lock.is_running,
        sleep: params.lock.sleep,
        stale_after_ms: params.lock.stale_after_ms,
        retry_delay_ms: params.lock.retry_delay_ms,
        max_attempts: params.lock.max_attempts,
    })?;
    let result = recover_interrupted_swap(
        params.fs,
        params.identities_dir,
        params.identity,
        &farm_root,
        params.classification.as_ref().map(|c| ClassificationPair {
            defaults: c.defaults,
            overlay: c.overlay,
        }),
    );
    lock.release(params.fs)?;
    Ok(result?)
}

/// Formats a non-empty [`RecoveryResult`] into a `FARM_SWAP_RECOVERED` warning diagnostic.
#[must_use]
pub fn recovery_diagnostics(recovery: &RecoveryResult, identity: &str) -> Vec<Diagnostic> {
    if !recovery.recovered {
        return Vec::new();
    }
    let mut parts = Vec::new();
    if !recovery.removed_scratch.is_empty() {
        parts.push(format!(
            "removed {} abandoned scratch tree(s)",
            recovery.removed_scratch.len()
        ));
    }
    if let Some(ref restored) = recovery.restored_from {
        parts.push(format!(
            "restored the farm from {restored}, which a previous launch was killed mid-swap"
        ));
    }
    if !recovery.completed.is_empty() {
        parts.push(format!(
            "finished carrying local state out of {} superseded farm(s)",
            recovery.completed.len()
        ));
    }
    if !recovery.auto_resolved.is_empty() {
        let suffix = if recovery.auto_resolved.len() == 1 {
            "y"
        } else {
            "ies"
        };
        parts.push(format!(
            "discarded {} superseded runtime entr{} ({}) — disposable per-machine state, safe to drop without asking",
            recovery.auto_resolved.len(),
            suffix,
            recovery.auto_resolved.join(", ")
        ));
    }
    if !recovery.retained.is_empty() {
        parts.push(format!(
            "kept {}, which still holds data the current farm also has an entry for — run `agent-shim identity resolve-conflicts {identity}` to resolve it interactively",
            recovery.retained.join(", ")
        ));
    }
    vec![Diagnostic {
        code: "FARM_SWAP_RECOVERED",
        severity: Severity::Warning,
        message: format!(
            "A previous launch left this identity's farm mid-swap. This launch {}.",
            parts.join("; ")
        ),
        subject: None,
        layer: None,
    }]
}

/// Runs [`recover_farm`] and forwards each `FARM_SWAP_RECOVERED` diagnostic line to `warn`.
///
/// # Errors
///
/// Returns [`IdentityLockError`] if the per-identity lock could not be acquired, or the fault that stopped the recovery.
pub fn recover_farm_warning(
    params: &RecoverFarmParams<'_>,
    warn: &mut dyn FnMut(&str),
) -> Result<(), IdentityLockError> {
    let recovery = recover_farm(params)?;
    for d in recovery_diagnostics(&recovery, params.identity) {
        warn(&format!("agent-shim: {}: {}", d.code, d.message));
    }
    Ok(())
}

struct ReconciliationOutcome {
    adopted: Vec<String>,
    conflicts: Vec<String>,
    diagnostics: Vec<Diagnostic>,
}

fn execute_reconciliation(
    fs: &dyn FarmFs,
    farm_root: &str,
    claude_home: &str,
    actions: &[ReconcileAction],
    now_ms: f64,
    classification: &ClassificationPair<'_>,
) -> Result<ReconciliationOutcome, SystemFault> {
    let mut heads_set = BTreeSet::new();
    for action in actions {
        if matches!(action, ReconcileAction::Skip { .. }) {
            continue;
        }
        if let Some(head) = action.rel().split('/').next().filter(|s| !s.is_empty()) {
            heads_set.insert(head.to_owned());
        }
    }
    let heads: Vec<String> = heads_set.into_iter().collect();
    let classified = classify_entries(&heads, classification.defaults, classification.overlay);

    let mut adopted = Vec::new();
    let mut conflicts = Vec::new();
    let mut diagnostics = Vec::new();

    for action in actions {
        match action {
            ReconcileAction::Skip { .. } => {}
            ReconcileAction::Adopt { rel } | ReconcileAction::AdoptConflict { rel } => {
                let head = rel.split('/').next().unwrap_or("");
                if classified.category_of(head) == Some("secret") {
                    diagnostics.push(Diagnostic {
                        code: "RECONCILE_SECRET_BLOCKED",
                        severity: Severity::Warning,
                        message: format!(
                            "\"{rel}\" was found in the farm but was not copied into ~/.claude: its top-level entry \"{head}\" is classified secret, and no configuration layer or reconciliation pass may move data across that floor."
                        ),
                        subject: Some(rel.clone()),
                        layer: None,
                    });
                    continue;
                }
                let from = join_path(farm_root, rel);
                let canonical = join_path(claude_home, rel);
                let canonical_parent = dirname(&canonical);
                if !canonical_parent.is_empty() {
                    fs.mkdirp(&canonical_parent)?;
                }
                if matches!(action, ReconcileAction::Adopt { .. }) {
                    fs.copy_recursive(&from, &canonical)?;
                    adopted.push(rel.clone());
                } else {
                    let preserved =
                        format!("{canonical}.farm-conflict-{}", js_number_string(now_ms));
                    fs.copy_recursive(&from, &preserved)?;
                    conflicts.push(rel.clone());
                }
            }
        }
    }

    Ok(ReconciliationOutcome {
        adopted,
        conflicts,
        diagnostics,
    })
}

/// Errors returned by [`resync_farm`].
#[derive(Debug)]
pub enum ResyncFarmError {
    Lock(IdentityLockError),
    IdentityGone { identity: String, message: String },
    Settings(SettingsError),
    Fs(SystemFault),
}

impl From<SystemFault> for ResyncFarmError {
    fn from(fault: SystemFault) -> Self {
        Self::Fs(fault)
    }
}

impl fmt::Display for ResyncFarmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lock(err) => write!(f, "{err}"),
            Self::IdentityGone { message, .. } => write!(f, "{message}"),
            Self::Settings(err) => write!(f, "{}: {}", err.name(), err.message()),
            Self::Fs(fault) => write!(f, "{fault}"),
        }
    }
}

impl std::error::Error for ResyncFarmError {}

/// Inputs to [`resync_farm`].
pub struct ResyncFarmParams<'a> {
    pub fs: &'a dyn FarmFs,
    pub identities_dir: &'a str,
    pub identity: &'a str,
    pub config_profile: Option<&'a str>,
    pub claude_home: &'a str,
    pub home: &'a str,
    pub cwd: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub branch: Option<String>,
    pub branch_detached: Option<bool>,
    pub cascade: &'a CascadeInput<'a>,
    pub classification: ClassificationPair<'a>,
    pub now: &'a dyn Fn() -> f64,
    pub unique_suffix: &'a str,
    pub identity_exists: Option<&'a dyn Fn() -> bool>,
    pub lock: FarmLockOptions<'a>,
}

/// Result of one farm resync run.
pub struct ResyncFarmResult {
    pub farm_root: String,
    pub no_op: bool,
    pub manifest: FarmManifestData,
    pub previous_manifest: Option<FarmManifestData>,
    pub resolved: ResolvedState,
    pub adopted: Vec<String>,
    pub recovery: RecoveryResult,
    pub diagnostics: Vec<Diagnostic>,
    pub retained_previous: Option<String>,
}

fn farm_already_matches(existing: &FarmManifestData, next: &FarmManifestData) -> bool {
    existing.identity == next.identity
        && existing.claude_home == next.claude_home
        && existing.materialised == next.materialised
        && existing.links == next.links
}

/// Synchronises one identity's farm to the resolved cascade atomically under the per-identity lock.
///
/// # Errors
///
/// Returns [`ResyncFarmError`] on lock contention, displaced/deleted identity, invalid statusline settings, or a file operation the system refused.
pub fn resync_farm(params: &ResyncFarmParams<'_>) -> Result<ResyncFarmResult, ResyncFarmError> {
    let farm_root = join_path(params.identities_dir, params.identity);
    let lock = acquire_identity_lock(&AcquireIdentityLockParams {
        identity: params.identity,
        dir: params.identities_dir,
        fs: params.fs,
        now_ms: params.now,
        pid: params.lock.pid,
        token: params.lock.token,
        is_running: params.lock.is_running,
        sleep: params.lock.sleep,
        stale_after_ms: params.lock.stale_after_ms,
        retry_delay_ms: params.lock.retry_delay_ms,
        max_attempts: params.lock.max_attempts,
    })
    .map_err(ResyncFarmError::Lock)?;

    let inner = (|| -> Result<ResyncFarmResult, ResyncFarmError> {
        let recovery = recover_interrupted_swap(
            params.fs,
            params.identities_dir,
            params.identity,
            &farm_root,
            Some(ClassificationPair {
                defaults: params.classification.defaults,
                overlay: params.classification.overlay,
            }),
        )?;

        if params.identity_exists.is_some_and(|check| !check()) {
            return Err(ResyncFarmError::IdentityGone {
                identity: params.identity.to_owned(),
                message: format!(
                    "The identity stored under identities/{} no longer exists: its directory was moved with `identity rename --move`, or it was removed, while this launch waited for it. Launch again by the identity's current name, if it has one.",
                    params.identity
                ),
            });
        }

        let previous_manifest = read_farm_manifest(params.fs, &farm_root)?;
        let scope = reconciliation_scope(params.fs, &farm_root, previous_manifest.as_ref())?;
        let farm_listing = collect_farm_listing(params.fs, &farm_root, &scope)?;
        let canonical_listing =
            collect_canonical_counterparts(params.fs, params.claude_home, &farm_listing)?;

        let (reconcile_actions, reconcile_diagnostics) = if scope.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let plan = plan_reconciliation(
                previous_manifest
                    .as_ref()
                    .map(|m| m.materialised.as_slice()),
                &farm_listing,
                &canonical_listing,
            );
            (plan.actions, plan.diagnostics)
        };

        let now_ms = (params.now)();
        let outcome = execute_reconciliation(
            params.fs,
            &farm_root,
            params.claude_home,
            &reconcile_actions,
            now_ms,
            &params.classification,
        )?;

        let assembled_for_policy = assemble_cascade(params.cascade);
        let flattened_for_policy = flatten_layers(&assembled_for_policy.layers, params.home)
            .map_err(ResyncFarmError::Settings)?;
        let descend = descend_policy(
            flattened_for_policy
                .rules
                .into_iter()
                .map(|(_, rule)| rule)
                .collect(),
        );

        let facts = build_entry_facts(&BuildEntryFactsParams {
            fs: params.fs,
            claude_home: params.claude_home,
            home: params.home,
            now_ms,
            env: params.env,
            branch: params.branch.clone(),
            branch_detached: params.branch_detached,
            descend: &descend,
        })?;

        let resolved = resolve_decisions(&ResolveDecisionsInput {
            facts: &facts,
            claude_home: params.claude_home,
            cascade: params.cascade,
            defaults: params.classification.defaults,
            overlay: params.classification.overlay,
        })
        .map_err(ResyncFarmError::Settings)?;

        let manifest = FarmManifestData {
            version: 1,
            built_at_ms: now_ms,
            identity: params.identity.to_owned(),
            config_profile: params.config_profile.map(str::to_owned),
            cwd: params.cwd.to_owned(),
            claude_home: params.claude_home.to_owned(),
            materialised: resolved.farm.materialised.clone(),
            links: resolved
                .farm
                .links
                .iter()
                .map(|(rel, target)| FarmManifestLink {
                    rel: rel.clone(),
                    target: target.clone(),
                })
                .collect(),
        };

        let mut diagnostics = resolved.diagnostics.clone();
        diagnostics.extend(reconcile_diagnostics);
        diagnostics.extend(outcome.diagnostics);
        diagnostics.extend(recovery_diagnostics(&recovery, params.identity));

        let farm_exists = params.fs.lstat(&farm_root)?.is_some();
        let nothing_adopted = outcome.adopted.is_empty() && outcome.conflicts.is_empty();
        if farm_exists
            && !recovery.recovered
            && nothing_adopted
            && let Some(ref prev_manifest) = previous_manifest
            && farm_already_matches(prev_manifest, &manifest)
        {
            return Ok(ResyncFarmResult {
                farm_root,
                no_op: true,
                manifest: prev_manifest.clone(),
                previous_manifest,
                resolved,
                adopted: outcome.adopted,
                recovery,
                diagnostics,
                retained_previous: None,
            });
        }

        let scratch_root = join_path(
            params.identities_dir,
            &format!(".{}.scratch.{}", params.identity, params.unique_suffix),
        );
        let previous_root = join_path(
            params.identities_dir,
            &format!(".{}.previous.{}", params.identity, params.unique_suffix),
        );
        build_scratch_tree(params.fs, &scratch_root, &resolved.farm, &manifest)?;
        let swap = swap_in(
            params.fs,
            &farm_root,
            &scratch_root,
            &previous_root,
            Some(ClassificationPair {
                defaults: params.classification.defaults,
                overlay: params.classification.overlay,
            }),
        )?;

        if let Some(ref retained) = swap.retained_previous {
            diagnostics.push(Diagnostic {
                code: "FARM_PREVIOUS_RETAINED",
                severity: Severity::Warning,
                message: format!(
                    "The superseded farm was left at {retained} because it still holds {}, which the new farm has its own entry for. Nothing was overwritten in either direction; run `agent-shim identity resolve-conflicts {}` to resolve it interactively.",
                    swap.collided.join(", "),
                    params.identity
                ),
                subject: Some(retained.clone()),
                layer: None,
            });
        }

        Ok(ResyncFarmResult {
            farm_root,
            no_op: false,
            manifest,
            previous_manifest,
            resolved,
            adopted: outcome.adopted,
            recovery,
            diagnostics,
            retained_previous: swap.retained_previous,
        })
    })();

    lock.release(params.fs).map_err(ResyncFarmError::Lock)?;
    inner
}

/// Resolution choice for one colliding entry between a retained previous farm and the live farm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FarmConflictChoice {
    KeepNew,
    KeepOld,
    Skip,
}

/// One colliding top-level entry across `previous_root` and `farm_root`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FarmConflict {
    pub previous_root: String,
    pub farm_root: String,
    pub name: String,
}

/// One resolved collision alongside the chosen action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFarmConflict {
    pub previous_root: String,
    pub farm_root: String,
    pub name: String,
    pub choice: FarmConflictChoice,
}

/// Inputs to [`resolve_farm_conflicts`].
pub struct ResolveFarmConflictsParams<'a> {
    pub fs: &'a dyn FarmFs,
    pub identities_dir: &'a str,
    pub identity: &'a str,
    pub classification: Option<ClassificationPair<'a>>,
}

/// Outcome of resolving conflicts across all retained `.<identity>.previous.*` directories.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolveFarmConflictsResult {
    pub resolved: Vec<ResolvedFarmConflict>,
    pub auto_resolved: Vec<String>,
    pub removed: Vec<String>,
    pub retained: Vec<String>,
}

/// Walks every `.<identity>.previous.*` directory on disk and applies `decide` to each non-runtime conflict.
///
/// # Errors
///
/// Returns the fault that stopped it; what was resolved before it stays resolved.
pub fn resolve_farm_conflicts(
    params: &ResolveFarmConflictsParams<'_>,
    decide: &mut dyn FnMut(&FarmConflict) -> FarmConflictChoice,
) -> Result<ResolveFarmConflictsResult, SystemFault> {
    let farm_root = join_path(params.identities_dir, params.identity);
    let mut prev_names: Vec<String> = params
        .fs
        .readdir(params.identities_dir)?
        .into_iter()
        .filter(|name| is_resync_farm_of(name, params.identity, "previous"))
        .collect();
    prev_names.sort();

    let mut out = ResolveFarmConflictsResult::default();
    for prev_name in prev_names {
        let previous_root = join_path(params.identities_dir, &prev_name);
        let carry = carry_over(&CarryOverParams {
            fs: params.fs,
            previous_root: &previous_root,
            farm_root: &farm_root,
            classification: params.classification.as_ref().map(|c| ClassificationPair {
                defaults: c.defaults,
                overlay: c.overlay,
            }),
        })?;
        out.auto_resolved.extend(carry.auto_resolved);
        let mut any_skipped = false;

        for name in carry.collided {
            let conflict = FarmConflict {
                previous_root: previous_root.clone(),
                farm_root: farm_root.clone(),
                name: name.clone(),
            };
            let choice = decide(&conflict);
            out.resolved.push(ResolvedFarmConflict {
                previous_root: previous_root.clone(),
                farm_root: farm_root.clone(),
                name: name.clone(),
                choice,
            });
            match choice {
                FarmConflictChoice::Skip => any_skipped = true,
                FarmConflictChoice::KeepNew => {
                    params
                        .fs
                        .remove_recursive(&join_path(&previous_root, &name))?;
                }
                FarmConflictChoice::KeepOld => {
                    let target = join_path(&farm_root, &name);
                    params.fs.remove_recursive(&target)?;
                    params
                        .fs
                        .rename(&join_path(&previous_root, &name), &target)?;
                }
            }
        }

        if any_skipped {
            out.retained.push(previous_root);
        } else {
            params.fs.remove_recursive(&previous_root)?;
            out.removed.push(previous_root);
        }
    }
    Ok(out)
}
