//! Sharing the runs of build scripts between checkouts, for the packages
//! named in `cargo-rust.build-scripts`.
//!
//! A build script may read anything, so its runs are only shared for
//! packages whose scripts were reviewed. A run is keyed by the script's
//! content, the package, the environment Cargo gives the script, and the
//! variables its C toolchain is found by. What the run read is only known
//! after it: the files and variables it declared with `rerun-if-changed`
//! and `rerun-if-env-changed`, or else every file of the package, as Cargo
//! checks itself. A stored run is restored when those still match, by
//! cloning its `OUT_DIR` and replaying what the script printed; units built
//! from the restored `OUT_DIR` are then restored too.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

use cargo_rust_store::{
    Entry, Input, Key, KeyHasher, Manifest, Origin, Provenance, Snapshot, Stat, UnitLock,
    UnitRecord, hash_bytes, read_file,
};
use cargo_util::ProcessBuilder;
use filetime::FileTime;
use tracing::debug;

use super::{Session, VOLATILE_ENV, walk_files};
use crate::compiler::{BuildRunner, Unit};
use crate::util::CargoResult;

/// Variables a C toolchain is found and configured by, which build scripts
/// do not always declare; their values go into every key.
const TOOL_ENV: &[&str] = &[
    "PATH",
    "CC",
    "CXX",
    "AR",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
];

/// The state of an input that is a directory: the names and contents of
/// the files below it.
const DIR_PREFIX: &str = "dir:";
/// The state of an input that does not exist.
const ABSENT: &str = "absent";

/// A build script run that may be restored from the store or stored after
/// running, prepared with the run.
pub struct ScriptShare {
    session: Arc<Session>,
    /// The unit's directory, holding `out/` and `run/`.
    unit_dir: PathBuf,
    out_dir: PathBuf,
    script: PathBuf,
    pkg_root: PathBuf,
    /// The files of a path package; `None` for a package from a registry
    /// or git, which never changes.
    package_files: Option<Vec<PathBuf>>,
}

/// A build script run about to happen or be restored.
pub struct ScriptStarted {
    share: ScriptShare,
    pre_key: Key,
    restored: Option<Output>,
    _lock: Option<UnitLock>,
    snapshot: Snapshot,
}

impl ScriptShare {
    /// Prepares sharing the run of `unit`'s build script, the program
    /// `script` writing into `out_dir`, if its package is one whose runs
    /// are shared.
    pub fn plan(
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        script: &Path,
        out_dir: &Path,
    ) -> CargoResult<Option<ScriptShare>> {
        let Some(session) = Session::get(build_runner)? else {
            return Ok(None);
        };
        let name = unit.pkg.name();
        if !session.build_scripts.iter().any(|n| *n == name.as_str())
            || session
                .private_profiles
                .iter()
                .any(|p| p.as_str() == unit.profile.name.as_str())
        {
            return Ok(None);
        }
        let Some(unit_dir) = out_dir.parent() else {
            return Ok(None);
        };
        let package_files = if unit.pkg.package_id().source_id().is_path() {
            let Ok(files) = crate::sources::path::list_files(&unit.pkg, build_runner.bcx.gctx)
            else {
                return Ok(None);
            };
            Some(
                files
                    .into_iter()
                    .filter(|e| e.is_file())
                    .map(|e| e.into_path_buf())
                    .collect(),
            )
        } else {
            None
        };
        Ok(Some(ScriptShare {
            session,
            unit_dir: unit_dir.to_path_buf(),
            out_dir: out_dir.to_path_buf(),
            script: script.to_path_buf(),
            pkg_root: unit.pkg.root().to_path_buf(),
            package_files,
        }))
    }

    /// Run just before the build script would: restores the run from the
    /// store if it holds one from the same inputs. Otherwise, holds the
    /// run's lock and records its known inputs for
    /// [`ScriptStarted::finish`]. `None` if the run cannot be keyed.
    pub fn start(self, cmd: &ProcessBuilder) -> Option<ScriptStarted> {
        let Some(pre_key) = self.pre_key(cmd) else {
            self.session
                .count(|r| *r.not_published.entry("not keyable").or_default() += 1);
            return None;
        };
        if let Some(output) = self.restore(&pre_key, cmd) {
            return Some(self.started(pre_key, Some(output), None));
        }
        let lock = self.session.store.lock(&pre_key).ok();
        if lock.as_ref().is_some_and(|l| l.waited) {
            // 另一个构建刚跑完同一个构建脚本：多半已经入库
            if let Some(output) = self.restore(&pre_key, cmd) {
                return Some(self.started(pre_key, Some(output), None));
            }
        }
        Some(self.started(pre_key, None, lock))
    }

    fn started(
        self,
        pre_key: Key,
        restored: Option<Output>,
        lock: Option<UnitLock>,
    ) -> ScriptStarted {
        let mut snapshot = Snapshot::new();
        if restored.is_none() {
            let session = &self.session;
            let known = session.store.known_inputs(&pre_key);
            let listed = session.store.entries(&pre_key);
            let listed = listed
                .iter()
                .flat_map(|e| e.manifest.inputs.iter().map(|i| &i.path));
            for path in known.iter().chain(listed) {
                let path = session.roots.denormalize_path(path);
                if path.is_dir() {
                    for file in walk_files(&path) {
                        session.snapshot_add(&mut snapshot, &file);
                    }
                }
                session.snapshot_add(&mut snapshot, &path);
            }
            for file in self.package_files.iter().flatten() {
                session.snapshot_add(&mut snapshot, file);
            }
        }
        ScriptStarted {
            share: self,
            pre_key,
            restored,
            _lock: lock,
            snapshot,
        }
    }

    /// The key of the run before its inputs are known.
    fn pre_key(&self, cmd: &ProcessBuilder) -> Option<Key> {
        let session = &self.session;
        let roots = &session.roots;
        let norm = |s: &OsStr| -> Option<String> { Some(roots.normalize(s.to_str()?)) };
        let mut h = KeyHasher::new("cargo-rust build script run");
        h.str(&session.rustc_version);
        h.key(&session.hash(&self.script)?.0);
        h.str(&norm(self.pkg_root.as_os_str())?);
        if let Some(cwd) = cmd.get_cwd() {
            h.str(&norm(cwd.as_os_str())?);
        }
        for (name, value) in cmd.get_envs() {
            if VOLATILE_ENV.contains(&name.as_str()) || name == "NUM_JOBS" {
                continue;
            }
            h.str(name);
            match value {
                Some(v) => h.str(&norm(v)?),
                None => h.str("\u{0}unset"),
            };
        }
        for name in TOOL_ENV {
            if cmd.get_envs().contains_key(*name) {
                continue;
            }
            h.str(name);
            match cmd.get_env(name) {
                Some(v) => h.str(&norm(&v)?),
                None => h.str("\u{0}unset"),
            };
        }
        Some(h.finish())
    }

    /// Restores the newest entry of `pre_key` whose inputs match this
    /// checkout, returning what the script printed.
    fn restore(&self, pre_key: &Key, cmd: &ProcessBuilder) -> Option<Output> {
        let session = &self.session;
        for entry in session.store.entries(pre_key) {
            if !self.verify(&entry, cmd) {
                continue;
            }
            let m = &entry.manifest;
            let origin = Origin::Restored(session.store.id().to_owned());
            let record = self.record(&m.files, m.provenance.clone(), Some(&entry), origin);
            // 记不下来源就不恢复：清库后找不到它，会一直用下去
            if !session.record(&self.unit_dir, record) {
                return None;
            }
            match self.restore_entry(&entry) {
                Ok(output) => {
                    session.count(|r| r.restored += 1);
                    debug!(
                        "cargo-rust: restored build script run {}",
                        entry.dir.display()
                    );
                    return Some(output);
                }
                // 换下一个条目；都不行就照常运行，构建脚本会覆盖恢复了一半的文件
                Err(e) => debug!("cargo-rust: cannot restore {}: {e}", entry.dir.display()),
            }
        }
        None
    }

    /// Whether every input `entry` lists is in the same state here, and
    /// every variable it declared has the same value.
    fn verify(&self, entry: &Entry, cmd: &ProcessBuilder) -> bool {
        let session = &self.session;
        let m = &entry.manifest;
        if m.bound.is_some() {
            return false;
        }
        for input in &m.inputs {
            let path = session.roots.denormalize_path(&input.path);
            let same = match &input.hash {
                None => path.exists(),
                Some(state) => self.state(&path).as_ref() == Some(state),
            };
            if !same {
                debug!(
                    "cargo-rust: {} differs from {}",
                    path.display(),
                    entry.dir.display()
                );
                return false;
            }
        }
        for (name, value) in &m.env {
            let now = match cmd.get_env(name) {
                Some(v) => match v.to_str() {
                    Some(s) => Some(session.roots.normalize(s)),
                    None => return false,
                },
                None => None,
            };
            if now != *value {
                return false;
            }
        }
        true
    }

    /// The state of an input path: the content hash of a file, the names and
    /// contents of the files below a directory, or that it does not exist.
    fn state(&self, path: &Path) -> Option<String> {
        if path.is_dir() {
            let mut files = walk_files(path)
                .iter()
                .map(|f| {
                    let name = f.strip_prefix(path).ok()?.to_str()?.replace('\\', "/");
                    Some(format!("{name}\t{}", self.session.hash(f)?.0.to_hex()))
                })
                .collect::<Option<Vec<_>>>()?;
            files.sort();
            let listing = hash_bytes(files.join("\n").as_bytes());
            return Some(format!("{DIR_PREFIX}{}", listing.to_hex()));
        }
        if !path.exists() {
            return Some(ABSENT.to_owned());
        }
        Some(self.session.hash(path)?.0.to_hex())
    }

    /// Clones the files of `entry` into `OUT_DIR`, checking each against
    /// the content hash the entry lists.
    fn restore_entry(&self, entry: &Entry) -> io::Result<Output> {
        let session = &self.session;
        let m = &entry.manifest;
        for (name, hex) in &m.files {
            let dst = self.out_dir.join(name);
            entry.restore_file(name, &dst)?;
            filetime::set_file_mtime(&dst, FileTime::now())?;
            let stat = Stat::of(&dst)?;
            let (key, hashed_at) = read_file(&dst, &stat)?;
            if key.to_hex() != *hex {
                return Err(io::Error::other(format!("`{name}` differs from its hash")));
            }
            session
                .index
                .lock()
                .unwrap()
                .remember(&dst, stat, key, hashed_at);
        }
        let text = |v: &[String]| {
            let mut s = v
                .iter()
                .map(|l| session.roots.denormalize(l))
                .collect::<Vec<_>>()
                .join("\n");
            if !s.is_empty() {
                s.push('\n');
            }
            s.into_bytes()
        };
        Ok(Output {
            status: Default::default(),
            stdout: text(&m.stdout),
            stderr: text(&m.stderr),
        })
    }

    /// The record of the unit for `<build-dir>/cargo-rust/units.json`. Its
    /// outputs include the script's stdout as Cargo keeps it, so removing
    /// them makes Cargo run the script again.
    fn record(
        &self,
        files: &[(String, String)],
        provenance: Provenance,
        entry: Option<&Entry>,
        origin: Origin,
    ) -> UnitRecord {
        let mut outputs: Vec<(String, String)> = files
            .iter()
            .map(|(name, hex)| (format!("out/{name}"), hex.clone()))
            .collect();
        outputs.push(("run/stdout".to_owned(), String::new()));
        UnitRecord {
            outputs,
            deps: Vec::new(),
            entry: entry.map(|e| e.dir.to_string_lossy().into_owned()),
            provenance,
            origin,
        }
    }
}

impl ScriptStarted {
    /// What the script printed, when the run was restored instead of run.
    pub fn restored(&self) -> Option<&Output> {
        self.restored.as_ref()
    }

    /// Stores the run after the script succeeded. Never fails the build: a
    /// run that cannot be stored only runs again elsewhere.
    pub fn finish(self, cmd: &ProcessBuilder, output: &Output) {
        if self.restored.is_some() {
            return;
        }
        let session = Arc::clone(&self.share.session);
        let reason = match self.publish(cmd, output) {
            Ok(Ok(new)) => {
                if new {
                    session.count(|r| r.published += 1);
                } else {
                    session.count(|r| *r.not_published.entry("already stored").or_default() += 1);
                }
                return;
            }
            Ok(Err(reason)) => reason,
            Err(e) => {
                debug!("cargo-rust: cannot store a build script run: {e}");
                "error"
            }
        };
        session.count(|r| *r.not_published.entry(reason).or_default() += 1);
        // 这次是本地跑的：盖掉以前从库里恢复的记录，清库时不必再跑
        let share = &self.share;
        let record = share.record(&[], session.built_here(), None, Origin::Compiled);
        session.record(&share.unit_dir, record);
    }

    /// Whether the stored entry is new, or why the run is not stored.
    fn publish(
        &self,
        cmd: &ProcessBuilder,
        output: &Output,
    ) -> CargoResult<Result<bool, &'static str>> {
        let share = &self.share;
        let session = &share.session;
        let roots = &session.roots;
        let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
            return Ok(Err("non-UTF-8 output"));
        };
        let Ok(stderr) = std::str::from_utf8(&output.stderr) else {
            return Ok(Err("non-UTF-8 output"));
        };

        // 声明了读哪些文件、哪些变量，就只核这些；什么都没声明时和 Cargo 一样看整个包
        let mut paths = Vec::new();
        let mut vars = Vec::new();
        let mut declared = false;
        for line in stdout.lines() {
            let Some(directive) = line
                .strip_prefix("cargo::")
                .or_else(|| line.strip_prefix("cargo:"))
            else {
                continue;
            };
            match directive.split_once('=') {
                Some(("rerun-if-changed", p)) => {
                    declared = true;
                    paths.push(cargo_util::paths::normalize_path(&share.pkg_root.join(p)));
                }
                Some(("rerun-if-env-changed", v)) => {
                    declared = true;
                    vars.push(v.to_owned());
                }
                _ => {}
            }
        }
        if !declared {
            paths.extend(share.package_files.iter().flatten().cloned());
        }
        paths.sort();
        paths.dedup();

        let mut inputs = Vec::new();
        let mut seen = Vec::new();
        let mut first_seen = false;
        let mut changed = false;
        for path in &paths {
            let Some(spelled) = path.to_str() else {
                return Ok(Err("non-UTF-8 path"));
            };
            let normalized = roots.normalize(spelled);
            if session.is_immutable(path) {
                inputs.push(Input {
                    path: normalized,
                    hash: None,
                });
                continue;
            }
            seen.push(normalized.clone());
            let files = if path.is_dir() {
                walk_files(path)
            } else if path.exists() {
                vec![path.clone()]
            } else {
                Vec::new()
            };
            for file in &files {
                if !self.snapshot.covers(file) {
                    first_seen = true;
                } else if session.hash(file).map(|(_, stat)| stat) != self.snapshot.stat(file) {
                    changed = true;
                }
            }
            if path.is_dir() && !self.snapshot.covers(path) {
                first_seen = true;
            }
            let Some(state) = share.state(path) else {
                return Ok(Err("an input cannot be read"));
            };
            inputs.push(Input {
                path: normalized,
                hash: Some(state),
            });
        }
        session.store.remember_inputs(&self.pre_key, &seen)?;
        if first_seen {
            return Ok(Err("inputs seen for the first time"));
        }
        if changed || self.snapshot.changed().is_some() {
            return Ok(Err("inputs changed while running"));
        }
        let mut env = Vec::new();
        for name in vars {
            let value = match cmd.get_env(&name) {
                Some(v) => match v.to_str() {
                    Some(s) => Some(roots.normalize(s)),
                    None => return Ok(Err("non-UTF-8 environment")),
                },
                None => None,
            };
            env.push((name, value));
        }
        env.sort();
        env.dedup();

        // OUT_DIR 里的文件写着本副本或构建目录的绝对路径时，别的副本用不了
        let checkout = roots.checkout().to_string_lossy().into_owned();
        let build = roots.build().to_string_lossy().into_owned();
        let staging = session.store.stage()?;
        let mut files = Vec::new();
        for file in walk_files(&share.out_dir) {
            let Some(name) = file
                .strip_prefix(&share.out_dir)
                .ok()
                .and_then(Path::to_str)
                .map(|n| n.replace('\\', "/"))
            else {
                staging.discard();
                return Ok(Err("non-UTF-8 path"));
            };
            let bytes = fs::read(&file)?;
            if contains(&bytes, checkout.as_bytes()) || contains(&bytes, build.as_bytes()) {
                staging.discard();
                return Ok(Err("an output names the checkout"));
            }
            staging.add_bytes(&name, &bytes)?;
            files.push((name, hash_bytes(&bytes).to_hex()));
        }
        if self.snapshot.changed().is_some() {
            staging.discard();
            return Ok(Err("inputs changed while running"));
        }
        files.sort();

        let lines = |s: &str| s.lines().map(|l| roots.normalize(l)).collect();
        let manifest = Manifest {
            format: cargo_rust_store::FORMAT,
            pre_key: self.pre_key.to_hex(),
            inputs,
            env,
            bound: None,
            files,
            dep_info: None,
            stdout: lines(stdout),
            stderr: lines(stderr),
            provenance: session.built_here(),
        };
        let (dir, new) = session.store.publish(staging, &manifest)?;
        debug!(
            "cargo-rust: stored build script run {} (new: {new})",
            dir.display()
        );
        let entry = Entry {
            dir,
            manifest: manifest.clone(),
        };
        let record = share.record(
            &manifest.files,
            manifest.provenance.clone(),
            Some(&entry),
            Origin::Compiled,
        );
        session.record(&share.unit_dir, record);
        Ok(Ok(new))
    }
}

/// Whether `needle` occurs in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && memchr::memmem::find(haystack, needle).is_some()
}
