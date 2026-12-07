//! Sharing the runs of build scripts between checkouts, for the packages
//! named in `cargo-rust.build-scripts`.
//!
//! A build script may read anything, so its runs are only shared for
//! packages whose scripts were reviewed, named alone or with the version
//! reviewed (`name@1.2.3`). A run is keyed by the script's content, the
//! package, the environment Cargo gives the script, the inherited variables
//! its C toolchain is found and configured by, and what the C compilers say
//! they are. What the run read is only known after it: the files and
//! variables it declared with `rerun-if-changed` and `rerun-if-env-changed`,
//! as Cargo parsed them, or else the files of the package and their list, as
//! Cargo checks itself. A stored run is restored when those still match, by
//! replacing `OUT_DIR` with its files and replaying what the script printed;
//! units built from the restored `OUT_DIR` are then restored too. Runs whose
//! `OUT_DIR` holds links, empty directories or executables, or whose output
//! names this checkout or a path outside `OUT_DIR`, are not stored.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};

use cargo_rust_store::{
    Entry, Input, Key, KeyHasher, Manifest, Origin, Provenance, Snapshot, Stat, UnitLock,
    UnitRecord, hash_bytes, read_file,
};
use cargo_util::ProcessBuilder;
use filetime::FileTime;
use tracing::debug;

use super::{Session, VOLATILE_ENV, walk_files};
use crate::compiler::BuildOutput;
use crate::compiler::{BuildRunner, Unit};
use crate::util::CargoResult;

/// Variables a C toolchain is found and configured by, which build scripts
/// do not always declare (the `cc` crate does not when told not to). Also
/// read with a `HOST_` or `TARGET_` prefix, or a target after `_` or `-`;
/// with `PATH` and `*_DEPLOYMENT_TARGET`, their inherited values go into
/// every key.
const TOOL_ENV: &[&str] = &[
    "CC",
    "CXX",
    "AR",
    "ARFLAGS",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "RANLIB",
    "RANLIBFLAGS",
    "NM",
    "CRATE_CC_NO_DEFAULTS",
    "CROSS_COMPILE",
    "SDKROOT",
    "DEVELOPER_DIR",
    "PKG_CONFIG",
    "CMAKE",
    "CLANG_PATH",
    "LIBCLANG_PATH",
    "BINDGEN_EXTRA_CLANG_ARGS",
];

/// Whether `name` is one of [`TOOL_ENV`].
fn is_tool_env(name: &str) -> bool {
    if name == "PATH" || name.ends_with("_DEPLOYMENT_TARGET") {
        return true;
    }
    let base = name
        .strip_prefix("HOST_")
        .or_else(|| name.strip_prefix("TARGET_"))
        .unwrap_or(name);
    TOOL_ENV.iter().any(|t| {
        base.strip_prefix(t)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['_', '-']))
    })
}

/// The inherited variables of [`TOOL_ENV`], sorted.
pub(super) fn tool_env<'a>(env: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(String, String)> {
    let mut out: Vec<_> = env
        .filter(|(name, _)| is_tool_env(name))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    out.sort();
    out
}

/// What the C and C++ compilers the `cc` crate picks for the target of
/// `cmd` say they are (`--version`), and for macOS the SDK's version and
/// build: compilers and SDKs updated in place keep their paths. `None` when
/// a compiler cannot be found or does not answer, as for the default
/// compilers of MSVC and of cross targets other than Windows GNU: then the
/// run is not shared.
fn toolchain(session: &Session, cmd: &ProcessBuilder) -> Option<String> {
    let get = |name: &str| cmd.get_env(name).and_then(|v| v.into_string().ok());
    let target = get("TARGET").unwrap_or_default();
    let host = get("HOST").unwrap_or_default();
    let path = get("PATH").unwrap_or_default();
    let cwd = cmd.get_cwd().map(Path::to_path_buf);
    let under = target.replace('-', "_");
    let kind = if target == host { "HOST" } else { "TARGET" };
    let mut programs = Vec::new();
    for (var, default, gnu) in [("CC", "cc", "gcc"), ("CXX", "c++", "g++")] {
        let set = [
            format!("{var}_{target}"),
            format!("{var}_{under}"),
            format!("{kind}_{var}"),
            var.to_owned(),
        ]
        .iter()
        .find_map(|n| get(n));
        // 交叉编译时 cc 还会按 CROSS_COMPILE、RUSTC_LINKER 推前缀：认不准就不共享
        let prefixed = get("CROSS_COMPILE").is_some() || get("RUSTC_LINKER").is_some();
        let program = match set {
            Some(v) => v,
            None if target == host && !target.contains("-msvc") => default.to_owned(),
            None if target.ends_with("-windows-gnu") && !prefixed => {
                let arch = target.split('-').next().unwrap_or_default();
                format!("{arch}-w64-mingw32-{gnu}")
            }
            None => return None,
        };
        programs.push((var, program));
    }
    let sdk = get("SDKROOT").unwrap_or_else(|| "macosx".to_owned());
    let developer = get("DEVELOPER_DIR").unwrap_or_default();
    // 相对路径的编译器要按脚本的工作目录找，工作目录也算进缓存键
    let relative = programs
        .iter()
        .any(|(_, p)| p.contains(['/', '\\']) && !Path::new(p).is_absolute());
    let cache_key = format!(
        "{target}\0{programs:?}\0{path}\0{sdk}\0{developer}\0{}",
        if relative {
            cwd.as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default()
        } else {
            Default::default()
        }
    );
    if let Some(known) = session.toolchains.lock().unwrap().get(&cache_key) {
        return known.clone();
    }
    // 探测用脚本自己的环境和工作目录：Cargo 给脚本单独设的变量（如 DEVELOPER_DIR）也带上
    let probe = |program: &str, args: &[&str]| -> Option<String> {
        let mut c = std::process::Command::new(program);
        c.args(args);
        for (name, value) in cmd.get_envs() {
            match value {
                Some(v) => c.env(name, v),
                None => c.env_remove(name),
            };
        }
        if let Some(cwd) = &cwd {
            c.current_dir(cwd);
        }
        let o = c.output().ok().filter(|o| o.status.success())?;
        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&o.stderr));
        Some(text)
    };
    let found = (|| {
        let mut out = String::new();
        for (var, program) in &programs {
            // 和 cc 一样：整个值是一个存在的文件时当作程序路径（路径里可以有空格），否则按空白拆
            let (exe, mut args): (&str, Vec<&str>) = if Path::new(program).is_file() {
                (program.as_str(), Vec::new())
            } else {
                let mut words = program.split_whitespace();
                (words.next()?, words.collect())
            };
            args.push("--version");
            out.push_str(&format!("{var}: {program}\n{}", probe(exe, &args)?));
        }
        if target.ends_with("-apple-darwin") {
            for what in ["--show-sdk-version", "--show-sdk-build-version"] {
                out.push_str(&probe("xcrun", &["--sdk", &sdk, what])?);
            }
        }
        Some(out)
    })();
    session
        .toolchains
        .lock()
        .unwrap()
        .insert(cache_key, found.clone());
    found
}

/// The state of an input that is a directory: the names and contents of
/// the files below it, and its empty directories.
const DIR_PREFIX: &str = "dir:";
/// The state of the files of a package Cargo checks whole: their names.
const PACKAGE_PREFIX: &str = "package:";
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
    /// The run, as `cargo rust why` names it.
    label: String,
}

/// The sharing of a build script run, planned by [`ScriptPlan::plan`] once
/// the run is known to happen: a build whose runs are all fresh opens no
/// session and lists no package.
#[derive(Clone, Default)]
pub struct ScriptPlan(Arc<Mutex<Option<ScriptShare>>>);

impl ScriptPlan {
    pub fn plan(
        &self,
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        script: &Path,
        out_dir: &Path,
    ) -> CargoResult<()> {
        *self.0.lock().unwrap() = ScriptShare::plan(build_runner, unit, script, out_dir)?;
        Ok(())
    }

    pub fn take(&self) -> Option<ScriptShare> {
        self.0.lock().unwrap().take()
    }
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
        let versioned = format!("{name}@{}", unit.pkg.version());
        if !session
            .build_scripts
            .iter()
            .any(|n| *n == name.as_str() || *n == versioned)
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
            label: format!(
                "{} {} (build script run)",
                unit.pkg.name(),
                unit.pkg.version()
            ),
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
            self.session
                .compiled(&self.label, "its inputs cannot be keyed".to_owned());
            return None;
        };
        let mut why = match self.restore(&pre_key, cmd) {
            Restore::Done(output) => return Some(self.started(pre_key, Some(output), None)),
            // 旧 OUT_DIR 留在备份里没挪回去：不再恢复，免得下一次替换清掉备份
            Restore::Stop => {
                let why = "the previous OUT_DIR could not be put back".to_owned();
                self.session.compiled(&self.label, why);
                return Some(self.started(pre_key, None, None));
            }
            Restore::Missed(why) => why,
        };
        let lock = self.session.store.lock(&pre_key).ok();
        if lock.as_ref().is_some_and(|l| l.waited) {
            // 另一个构建刚跑完同一个构建脚本：多半已经入库
            match self.restore(&pre_key, cmd) {
                Restore::Done(output) => return Some(self.started(pre_key, Some(output), None)),
                Restore::Missed(again) => why = again,
                Restore::Stop => {}
            }
        }
        self.session.compiled(&self.label, why);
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
                    // 子目录也记下：没有文件的子目录在运行中出现或消失也算改动
                    for dir in walk_dirs(&path) {
                        session.snapshot_add(&mut snapshot, &dir);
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
        h.str("\u{0}inherited");
        for (name, value) in &session.tool_env {
            if cmd.get_envs().contains_key(name) {
                continue;
            }
            h.str(name);
            h.str(&roots.normalize(value));
        }
        h.str(&toolchain(session, cmd)?);
        Some(h.finish())
    }

    /// Restores the newest entry of `pre_key` whose inputs match this
    /// checkout, returning what the script printed.
    fn restore(&self, pre_key: &Key, cmd: &ProcessBuilder) -> Restore {
        let session = &self.session;
        let mut miss = None;
        for entry in session.store.entries(pre_key) {
            if let Err(why) = self.verify(&entry, cmd) {
                miss.get_or_insert(why);
                continue;
            }
            let m = &entry.manifest;
            let origin = Origin::Restored(session.store.id().to_owned());
            let record = self.record(&m.files, m.provenance.clone(), Some(&entry), origin);
            // 记不下来源就不恢复：清库后找不到它，会一直用下去
            if !session.record(&self.unit_dir, record) {
                return Restore::Missed("where it would come from cannot be recorded".to_owned());
            }
            session.store.mark_used(&entry.dir);
            match self.restore_entry(&entry) {
                Ok(output) => {
                    session.count(|r| r.restored += 1);
                    debug!(
                        "cargo-rust: restored build script run {}",
                        entry.dir.display()
                    );
                    return Restore::Done(output);
                }
                // 换下一个条目；都不行就照常运行，OUT_DIR 没有动过
                Err(RestoreFailed::Untouched(e)) => {
                    debug!("cargo-rust: cannot restore {}: {e}", entry.dir.display());
                    miss.get_or_insert_with(|| "the stored run cannot be restored".to_owned());
                }
                // 旧的 OUT_DIR 挪不回去了：留着备份，不再试别的条目（下一次会先清掉备份所在的位置）
                Err(RestoreFailed::Displaced(e, aside)) => {
                    // 脚本照常运行，它和 Cargo 一样预期 OUT_DIR 已经建好
                    let _ = fs::create_dir_all(&self.out_dir);
                    debug!(
                        "cargo-rust: cannot restore {}: {e}; the previous OUT_DIR is in {}",
                        entry.dir.display(),
                        aside.display()
                    );
                    return Restore::Stop;
                }
            }
        }
        Restore::Missed(miss.unwrap_or_else(|| super::NOT_STORED.to_owned()))
    }

    /// Whether every input `entry` lists is in the same state here, and
    /// every variable it declared has the same value.
    fn verify(&self, entry: &Entry, cmd: &ProcessBuilder) -> Result<(), String> {
        let session = &self.session;
        let m = &entry.manifest;
        if m.bound.is_some() {
            return Err("the stored run names another checkout's path".to_owned());
        }
        for input in &m.inputs {
            let path = session.roots.denormalize_path(&input.path);
            let same = match &input.hash {
                None => path.exists(),
                Some(state) if state.starts_with(PACKAGE_PREFIX) => {
                    self.package_state().as_ref() == Some(state)
                }
                Some(state) => self.state(&path).as_ref() == Some(state),
            };
            if !same {
                debug!(
                    "cargo-rust: {} differs from {}",
                    path.display(),
                    entry.dir.display()
                );
                return Err(session.differs(&path));
            }
        }
        for (name, value) in &m.env {
            let now = match cmd.get_env(name) {
                Some(v) => match v.to_str() {
                    Some(s) => Some(session.roots.normalize(s)),
                    None => return Err(format!("the environment variable `{name}` is not UTF-8")),
                },
                None => None,
            };
            if now != *value {
                return Err(format!("the environment variable `{name}` differs"));
            }
        }
        Ok(())
    }

    /// The state of an input path: the content hash of a file, the names and
    /// contents of the files below a directory, or that it does not exist.
    /// Links and other special files below a directory are not supported:
    /// `None`.
    fn state(&self, path: &Path) -> Option<String> {
        if path.is_dir() {
            let mut lines = Vec::new();
            let mut stack = vec![path.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let name = |p: &Path| Some(p.strip_prefix(path).ok()?.to_str()?.replace('\\', "/"));
                let mut empty = true;
                for entry in fs::read_dir(&dir).ok()? {
                    let entry = entry.ok()?;
                    empty = false;
                    let kind = entry.file_type().ok()?;
                    let p = entry.path();
                    if kind.is_dir() {
                        stack.push(p);
                    } else if kind.is_file() {
                        let hash = self.session.hash(&p)?.0.to_hex();
                        lines.push(format!("{}\t{hash}", name(&p)?));
                    } else {
                        return None;
                    }
                }
                if empty && dir != path {
                    lines.push(format!("{}/", name(&dir)?));
                }
            }
            lines.sort();
            let listing = hash_bytes(lines.join("\n").as_bytes());
            return Some(format!("{DIR_PREFIX}{}", listing.to_hex()));
        }
        if !path.exists() {
            return Some(ABSENT.to_owned());
        }
        Some(self.session.hash(path)?.0.to_hex())
    }

    /// The names of the files of a path package, relative to its root.
    fn package_state(&self) -> Option<String> {
        let mut names = self
            .package_files
            .as_ref()?
            .iter()
            .map(|f| {
                Some(
                    f.strip_prefix(&self.pkg_root)
                        .ok()?
                        .to_str()?
                        .replace('\\', "/"),
                )
            })
            .collect::<Option<Vec<_>>>()?;
        names.sort();
        let listing = hash_bytes(names.join("\n").as_bytes());
        Some(format!("{PACKAGE_PREFIX}{}", listing.to_hex()))
    }

    /// Replaces `OUT_DIR` with clones of the files of `entry`, checking each
    /// against the content hash the entry lists.
    fn restore_entry(&self, entry: &Entry) -> Result<Output, RestoreFailed> {
        let session = &self.session;
        let m = &entry.manifest;
        // 先在旁边的临时目录里恢复并核对，全对了再整个换掉 OUT_DIR：
        // 本副本以前跑出来的旧文件不留下，恢复失败时 OUT_DIR 也原样不动
        let staged = self
            .unit_dir
            .join(format!("out.restoring-{}", std::process::id()));
        let _ = fs::remove_dir_all(&staged);
        let filled = (|| {
            fs::create_dir_all(&staged)?;
            let mut keys = Vec::new();
            for (name, hex) in &m.files {
                let dst = staged.join(name);
                entry.restore_file(name, &dst)?;
                filetime::set_file_mtime(&dst, FileTime::now())?;
                let (key, hashed_at) = read_file(&dst, &Stat::of(&dst)?)?;
                if key.to_hex() != *hex {
                    return Err(io::Error::other(format!("`{name}` differs from its hash")));
                }
                keys.push((name, key, hashed_at));
            }
            Ok(keys)
        })();
        let keys = match filled {
            Ok(keys) => keys,
            Err(e) => {
                let _ = fs::remove_dir_all(&staged);
                return Err(RestoreFailed::Untouched(e));
            }
        };
        // 替换可以回滚：旧目录先挪到一边，新目录改名失败就挪回去；挪不回去时留着备份并停下
        let aside = self
            .unit_dir
            .join(format!("out.replaced-{}", std::process::id()));
        let _ = fs::remove_dir_all(&aside);
        let moved = match fs::rename(&self.out_dir, &aside) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                let _ = fs::remove_dir_all(&staged);
                return Err(RestoreFailed::Untouched(e));
            }
        };
        if let Err(e) = fs::rename(&staged, &self.out_dir) {
            let _ = fs::remove_dir_all(&staged);
            if moved {
                if let Err(back) = fs::rename(&aside, &self.out_dir) {
                    return Err(RestoreFailed::Displaced(
                        io::Error::other(format!("{e}; moving it back: {back}")),
                        aside,
                    ));
                }
            }
            return Err(RestoreFailed::Untouched(e));
        }
        if moved {
            let _ = fs::remove_dir_all(&aside);
        }
        // 已经换好了：记不进内容索引只是下次要重新算哈希，不算恢复失败
        let mut index = session.index.lock().unwrap();
        for (name, key, hashed_at) in keys {
            let dst = self.out_dir.join(name);
            if let Ok(stat) = Stat::of(&dst) {
                index.remember(&dst, stat, key, hashed_at);
            }
        }
        drop(index);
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
    pub fn finish(self, cmd: &ProcessBuilder, output: &Output, parsed: &BuildOutput) {
        if self.restored.is_some() {
            return;
        }
        let session = Arc::clone(&self.share.session);
        let reason = match self.publish(cmd, output, parsed) {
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
        parsed: &BuildOutput,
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

        // 声明了读哪些文件、哪些变量，就只核这些；什么都没声明时和 Cargo 一样看整个包，
        // 连同包里有哪些文件。声明用 Cargo 自己解析的，两边认的输入才一致
        let mut paths: Vec<PathBuf> = parsed
            .rerun_if_changed
            .iter()
            .map(|p| cargo_util::paths::normalize_path(&share.pkg_root.join(p)))
            .collect();
        let vars = parsed.rerun_if_env_changed.clone();
        let mut inputs = Vec::new();
        if paths.is_empty() && vars.is_empty() {
            let (Some(files), Some(state)) = (&share.package_files, share.package_state()) else {
                return Ok(Err("an input cannot be read"));
            };
            paths.extend(files.iter().cloned());
            inputs.push(Input {
                path: roots.normalize(&share.pkg_root.to_string_lossy()),
                hash: Some(state),
            });
        }
        paths.sort();
        paths.dedup();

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
            // 没见过的路径（包括现在不存在的）都要等下次带着运行前快照再入库
            if !self.snapshot.covers(path) {
                first_seen = true;
            }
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

        // 交给 rustc 的变量指向的文件不在条目里：只有 OUT_DIR、不可变来源，
        // 以及回放时会换成对方路径的本副本源码（构建目录除外）可以
        for (_, value) in &parsed.env {
            let path = Path::new(value);
            let elsewhere = path.is_absolute()
                && path.exists()
                && !path.starts_with(&share.out_dir)
                && !session.is_immutable(path)
                && (path.starts_with(roots.build()) || !path.starts_with(roots.checkout()));
            if elsewhere {
                return Ok(Err("an output names a path outside OUT_DIR"));
            }
        }
        if let Some(reason) = unsupported_outputs(&share.out_dir) {
            return Ok(Err(reason));
        }
        // OUT_DIR 里的文件写着本副本或构建目录的绝对路径时，别的副本用不了
        let names = roots_spelled(roots.checkout(), roots.build());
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
            if names.iter().any(|n| contains(&bytes, n.as_bytes())) {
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

/// What trying to restore a run came to.
enum Restore {
    Done(Output),
    /// Why no stored run was restored.
    Missed(String),
    /// `OUT_DIR` is kept aside and could not be moved back: not to be tried
    /// again in this build.
    Stop,
}

/// Why a stored run could not be restored.
enum RestoreFailed {
    /// `OUT_DIR` is as it was: another entry may be tried.
    Untouched(io::Error),
    /// `OUT_DIR` was moved aside, to this directory, and could not be moved
    /// back: nothing more is tried, so that it is kept.
    Displaced(io::Error, PathBuf),
}

/// Every directory below `dir`.
fn walk_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                out.push(entry.path());
                stack.push(entry.path());
            }
        }
    }
    out
}

/// Why the files of `out_dir` cannot be stored as they are: links, other
/// special files, empty directories, or executables, which an entry does not
/// hold.
fn unsupported_outputs(out_dir: &Path) -> Option<&'static str> {
    let mut stack = vec![out_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(list) = fs::read_dir(&dir) else {
            return Some("an output cannot be read");
        };
        let mut empty = true;
        for entry in list {
            let Ok(entry) = entry else {
                return Some("an output cannot be read");
            };
            empty = false;
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(t) if t.is_file() => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if entry
                            .metadata()
                            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
                        {
                            return Some("an output is executable");
                        }
                    }
                }
                _ => return Some("an output is a link or special file"),
            }
        }
        if empty && dir != out_dir {
            return Some("an output is an empty directory");
        }
    }
    None
}

/// The spellings of the checkout and build roots an output may hold: as
/// given and resolved, and on Windows with either separator.
fn roots_spelled(checkout: &Path, build: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for root in [checkout, build] {
        let resolved = fs::canonicalize(root).ok();
        for p in std::iter::once(root).chain(resolved.as_deref()) {
            let s = p.to_string_lossy().into_owned();
            if cfg!(windows) {
                let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned();
                out.push(s.replace('\\', "/"));
                out.push(s.replace('\\', "\\\\"));
                out.push(s);
            } else {
                out.push(s);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Whether `needle` occurs in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && memchr::memmem::find(haystack, needle).is_some()
}
