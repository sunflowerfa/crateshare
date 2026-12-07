//! Sharing compiled units between the checkouts of a project.
//!
//! Every checkout keeps its own build directory. Before rustc runs for a
//! unit, [`UnitShare::start`] looks the unit up in a [`Store`] shared by the
//! checkouts and, on a hit, clones the stored outputs into the build
//! directory and replays what rustc printed, instead of running it. On a
//! miss rustc runs as usual and [`Started::finish`] stores the outputs. See
//! the `cargo-rust-store` crate for the rules that keep this correct.
//!
//! The store is found from the `[cargo-rust]` table of the configuration
//! (`store = "<dir>"`, relative to the directory holding `.cargo/`), else in
//! the repository's common git directory, `.git/cargo-rust`, so every
//! worktree of a repository shares one. `CARGO_RUST=0` or
//! `cargo-rust.enabled = false` turns it off.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use cargo_rust_store::{
    CheckoutUse, ContentIndex, Entry, Input, Key, KeyHasher, Kind, Manifest, Origin, Provenance,
    Roots, Snapshot, Stat, Store, UnitLock, UnitRecord, Units, UnitsLock, hash_bytes, read_file,
    warm::{Journal, WarmUnit},
};
use cargo_util::{ProcessBuilder, paths};
use filetime::FileTime;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::compiler::build_runner::OutputFile;
use crate::compiler::{
    BuildContext, BuildRunner, CompileMode, CrateType, Executor, FileFlavor, Unit, fingerprint,
};
use crate::context::ConfigRelativePath;
use crate::util::{CargoResult, GlobalContext};
use crate::workspace::{PackageId, Target, Workspace};

mod script;
pub use script::ScriptPlan;

/// The `[cargo-rust]` configuration table.
#[derive(Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct Config {
    enabled: Option<bool>,
    store: Option<ConfigRelativePath>,
    /// Profiles never stored nor restored. Release builds that ship
    /// should not depend on the store being right.
    private_profiles: Option<Vec<String>>,
    /// Packages whose build script runs are shared, once reviewed: what a
    /// build script reads without declaring it is not verified.
    build_scripts: Option<Vec<String>>,
    /// Whether restored units compiled incrementally are compiled again in
    /// the background for their caches (on unless `false`).
    warm_incremental: Option<bool>,
    /// Read by `cargo rust gc`; named here so Cargo does not warn about it.
    #[allow(dead_code, reason = "read by the gc tool")]
    max_size: Option<serde::de::IgnoredAny>,
}

const DEFAULT_PRIVATE_PROFILES: &[&str] = &["dist"];

/// Environment variables that change what rustc produces without being
/// passed by Cargo; their values go into every key.
const RUSTC_ENV: &[&str] = &[
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
    "SDKROOT",
    "RUSTC_BOOTSTRAP",
    "LIB",
    "LIBPATH",
    "INCLUDE",
];

/// Set by Cargo for rustc but different on every run (jobserver handles).
const VOLATILE_ENV: &[&str] = &["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];

/// What the store needs for one build.
pub struct Session {
    store: Store,
    roots: Roots,
    /// rustc's spelling, relative to the workspace root, of the checkout root
    /// and of the build directory, for `--remap-path-prefix`.
    remap: Vec<(PathBuf, String)>,
    rustc_version: String,
    /// Directories whose files never change once written (registry and git
    /// sources): they are checked to exist, not hashed.
    immutable: Vec<PathBuf>,
    private_profiles: Vec<String>,
    build_scripts: Vec<String>,
    /// The inherited variables build script runs are keyed by, see
    /// [`script::tool_env`].
    tool_env: Vec<(String, String)>,
    /// What the C compilers of each target say they are, see `script`.
    toolchains: Mutex<BTreeMap<String, Option<String>>>,
    index: Mutex<ContentIndex>,
    index_path: PathBuf,
    report_path: PathBuf,
    provenance: Provenance,
    report: Mutex<Report>,
    /// Where each unit of the build directory came from, see
    /// [`cargo_rust_store::UnitRecord`].
    units: Mutex<Units>,
    units_path: PathBuf,
    /// This build's log of restored units, see [`Session::record`].
    log_path: PathBuf,
    /// The `cargo-rust` tool, run once a day to clean the store, and after
    /// builds that restored units to warm their incremental caches.
    gc_tool: Option<PathBuf>,
    /// Where restored units to warm are listed, when they are warmed, see
    /// [`cargo_rust_store::warm`].
    warm_dir: Option<PathBuf>,
    /// Whether this build listed units to warm.
    warm_listed: std::sync::atomic::AtomicBool,
    /// The variables that pick the toolchain, for the rustc run later.
    rustup_env: Vec<(String, Option<String>)>,
    /// The rustc of this build: units run through a wrapper are not warmed.
    rustc_path: PathBuf,
}

/// What happened to the units of a build, written to
/// `<build-dir>/cargo-rust/last-build.json`.
#[derive(Default, Serialize)]
struct Report {
    restored: u32,
    published: u32,
    /// Why units compiled here were not stored.
    not_published: BTreeMap<&'static str, u32>,
    /// When the build ended, in seconds since the epoch.
    finished_at: u64,
    /// The units compiled, and build scripts run, here rather than
    /// restored, and why; see `cargo rust why`.
    compiled: Vec<Compiled>,
}

#[derive(Serialize)]
struct Compiled {
    unit: String,
    why: String,
}

/// Why a unit is compiled when no stored build of it was found.
const NOT_STORED: &str = "not stored yet from the same flags, dependencies and toolchain";

/// What the key of a unit was made of, kept in the unit's directory to
/// tell why a later build of it found nothing stored: the store keys a unit
/// by the content of its files and dependencies too.
#[derive(Default, Serialize, Deserialize)]
struct Sketch {
    toolchain: String,
    flags: String,
    deps: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
}

/// The file in a unit's directory holding its [`Sketch`].
const SKETCH: &str = "cargo-rust-key.json";

/// The crate an artifact file name is of: `libbar-0123abcd.rmeta` is `bar`.
fn crate_of(file: &str) -> &str {
    let stem = file.split_once('.').map_or(file, |(s, _)| s);
    let stem = stem.rsplit_once('-').map_or(stem, |(s, _)| s);
    stem.strip_prefix("lib").unwrap_or(stem)
}

/// Lists names as `a`, `a` and `b`, or `a`, `b` and 3 more.
fn listed(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().take(2).map(|n| format!("`{n}`")).collect();
    match names.len() {
        0 | 1 => quoted.concat(),
        2 => quoted.join(" and "),
        n => format!("{} and {} more", quoted.join(", "), n - 2),
    }
}

/// How a unit is named in `cargo rust why`.
fn label(unit: &Unit) -> String {
    format!(
        "{} {} ({})",
        unit.pkg.name(),
        unit.pkg.version(),
        unit.target.description_named()
    )
}

/// One session per build directory and build; units of a build share it.
static SESSIONS: Mutex<Vec<(PathBuf, Option<Weak<Session>>)>> = Mutex::new(Vec::new());

impl Session {
    fn get(build_runner: &BuildRunner<'_, '_>) -> CargoResult<Option<Arc<Session>>> {
        let config = &build_runner.bcx.build_config;
        // `cargo fix` 与强制重编：只关这一次构建，不记进下面的缓存
        if config.force_rebuild || config.primary_unit_rustc.is_some() {
            return Ok(None);
        }
        let build = build_runner.bcx.ws.build_dir().into_path_unlocked();
        let mut sessions = SESSIONS.lock().unwrap();
        if let Some((_, slot)) = sessions.iter().find(|(b, _)| *b == build) {
            match slot {
                None => return Ok(None),
                Some(weak) => {
                    if let Some(session) = weak.upgrade() {
                        return Ok(Some(session));
                    }
                }
            }
        }
        sessions.retain(|(b, _)| *b != build);
        // 共享出了问题只关共享，构建照常进行
        let session = match Session::new(build_runner, &build) {
            Ok(session) => session.map(Arc::new),
            Err(e) => {
                let msg = format!("cargo-rust: not sharing build units: {e:#}");
                build_runner.bcx.gctx.shell().warn(msg)?;
                None
            }
        };
        sessions.push((build, session.as_ref().map(Arc::downgrade)));
        Ok(session)
    }

    fn new(build_runner: &BuildRunner<'_, '_>, build: &Path) -> CargoResult<Option<Session>> {
        let bcx = build_runner.bcx;
        let gctx = bcx.gctx;
        let ws = bcx.ws;
        // 旧布局里所有依赖共用一个 deps 目录，不能按单元取依赖的产物；
        // 细粒度锁下同一档位的构建可以并行，清理旧库恢复的产物时会删到别人正在用的
        if !gctx.cli_unstable().build_dir_new_layout || gctx.cli_unstable().fine_grain_locking {
            return Ok(None);
        }
        let Some((store_dir, config)) = configured_store(gctx, ws.root(), true)? else {
            return Ok(None);
        };

        let Some(checkout) = checkout_root(bcx) else {
            return Ok(None);
        };
        let Some(roots) = Roots::new(&checkout, build) else {
            return Ok(None);
        };

        paths::create_dir_all(build)?;
        paths::create_dir_all(&store_dir)?;
        // 只在同一卷上共享：克隆才零拷贝，也不把产物写到别的盘上
        let same_volume = same_volume(&store_dir, build);
        if !same_volume {
            gctx.shell().warn(format!(
                "cargo-rust: not sharing build units: the store `{}` is on another volume than \
                 the build directory `{}`",
                store_dir.display(),
                build.display()
            ))?;
            return Ok(None);
        }
        let store = match Store::open(&store_dir) {
            Ok(s) => s,
            Err(e) => {
                debug!("cargo-rust: cannot open store {}: {e}", store_dir.display());
                return Ok(None);
            }
        };

        let mut remap = Vec::new();
        if let Ok(up) = ws.root().strip_prefix(&checkout) {
            let rel = up.components().map(|_| "..").collect::<Vec<_>>().join("/");
            remap.push((
                checkout.clone(),
                if rel.is_empty() { ".".into() } else { rel },
            ));
        }
        if let Ok(rel) = build.strip_prefix(ws.root()) {
            if let Some(rel) = rel.to_str() {
                remap.push((build.to_path_buf(), rel.replace('\\', "/")));
            }
        }

        let home = gctx.home().as_path_unlocked();
        let mut private_profiles = config.private_profiles.unwrap_or_else(|| {
            DEFAULT_PRIVATE_PROFILES
                .iter()
                .map(|s| s.to_string())
                .collect()
        });
        private_profiles.sort();
        let private_dir = build.join("cargo-rust");
        paths::create_dir_all(&private_dir)?;
        let gc_tool = Some(
            home.join("bin")
                .join(format!("cargo-rust{}", std::env::consts::EXE_SUFFIX)),
        )
        .filter(|p| p.is_file());
        // Windows 上 warm 被强杀后，它起的 rustc 不再拿着构建锁：先只在 Unix 上预热
        let warm_dir = (cfg!(unix) && config.warm_incremental != Some(false) && gc_tool.is_some())
            .then(|| private_dir.join("warm"));
        let rustup_env = ["RUSTUP_TOOLCHAIN", "RUSTUP_HOME"]
            .into_iter()
            .map(|name| {
                let value = gctx
                    .get_env_os(name)
                    .and_then(|v| v.to_str().map(str::to_owned));
                (name.to_owned(), value)
            })
            .collect();
        Ok(Some(Session {
            store,
            remap,
            rustc_version: bcx.rustc().verbose_version.clone(),
            immutable: vec![
                home.join("registry").join("src"),
                home.join("git").join("checkouts"),
            ],
            private_profiles,
            build_scripts: config.build_scripts.unwrap_or_default(),
            tool_env: script::tool_env(gctx.env()),
            toolchains: Mutex::new(BTreeMap::new()),
            index: Mutex::new(ContentIndex::load(&private_dir.join("index.json"))),
            index_path: private_dir.join("index.json"),
            report_path: private_dir.join("last-build.json"),
            provenance: Provenance {
                checkout: checkout.to_string_lossy().into_owned(),
                commit: git_head(ws.root()),
                built_at: 0,
                tool: format!("cargo {}", crate::version()),
            },
            report: Mutex::new(Report::default()),
            units: Mutex::new(Units::new()),
            units_path: private_dir.join("units.json"),
            log_path: private_dir.join(format!("units-{}.log", std::process::id())),
            gc_tool,
            warm_dir,
            warm_listed: std::sync::atomic::AtomicBool::new(false),
            rustup_env,
            rustc_path: bcx.rustc().path.clone(),
            roots,
        }))
    }

    /// The content hash and stat of a regular file, from the index when it
    /// did not change.
    fn hash(&self, path: &Path) -> Option<(Key, Stat)> {
        let stat = Stat::of(path).ok()?;
        if stat.kind != Kind::File {
            return None;
        }
        if let Some(key) = self.index.lock().unwrap().cached(path, &stat) {
            return Some((key, stat));
        }
        // 读文件时不占着索引的锁：别的单元同时也在算哈希
        let (key, hashed_at) = read_file(path, &stat).ok()?;
        self.index
            .lock()
            .unwrap()
            .remember(path, stat, key, hashed_at);
        Some((key, stat))
    }

    fn is_immutable(&self, path: &Path) -> bool {
        self.immutable.iter().any(|d| path.starts_with(d))
    }

    /// Records the stat of `path` before compiling, comparing in full the
    /// path components that only this build should touch.
    fn snapshot_add(&self, snapshot: &mut Snapshot, path: &Path) {
        if self.is_immutable(path) {
            return;
        }
        let full_from = if path.starts_with(self.roots.build()) {
            // 构建期间 cargo 会在构建目录各级里不断新建单元目录：只全比文件所在的那一级
            path.parent().unwrap_or(path)
        } else if path.starts_with(self.roots.checkout()) {
            self.roots.checkout()
        } else {
            path
        };
        snapshot.add(path, full_from);
    }

    fn count(&self, f: impl FnOnce(&mut Report)) {
        f(&mut self.report.lock().unwrap());
    }

    /// Notes that `unit` is compiled, or run, here rather than restored.
    fn compiled(&self, unit: &str, why: String) {
        let unit = unit.to_owned();
        self.count(|r| r.compiled.push(Compiled { unit, why }));
    }

    /// Why an input listed by a stored build does not match here.
    fn differs(&self, path: &Path) -> String {
        let shown = path.strip_prefix(self.roots.checkout()).unwrap_or(path);
        if path.exists() {
            format!("`{}` changed", shown.display())
        } else {
            format!("`{}` is missing", shown.display())
        }
    }

    /// Records where the unit in `out_dir` came from. A unit about to be
    /// restored is first written to this build's log, so it is found when
    /// its store is gone even if the build is interrupted; `false` if that
    /// fails, and the unit must not be restored. The log is written holding
    /// the lock of the records, which is held while logs are merged.
    fn record(&self, out_dir: &Path, record: UnitRecord) -> bool {
        let Some(rel) = out_dir
            .strip_prefix(self.roots.build())
            .ok()
            .and_then(Path::to_str)
        else {
            return false;
        };
        let rel = rel.replace('\\', "/");
        if matches!(record.origin, Origin::Restored(_)) {
            let logged = serde_json::to_vec(&(&rel, &record))
                .map_err(io::Error::other)
                .and_then(|mut line| {
                    line.push(b'\n');
                    let _lock = UnitsLock::acquire(&self.units_path)?;
                    let mut log = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&self.log_path)?;
                    io::Write::write_all(&mut log, &line)
                });
            if let Err(e) = logged {
                debug!("cargo-rust: cannot log a restored unit: {e}");
                return false;
            }
        }
        self.units.lock().unwrap().insert(rel, record);
        true
    }

    /// Provenance of a unit built now by this build.
    fn built_here(&self) -> Provenance {
        Provenance {
            built_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            ..self.provenance.clone()
        }
    }
}

impl Session {
    /// Starts `cargo rust gc --auto` in the background, at most once a day.
    fn start_gc(&self) {
        let Some(tool) = &self.gc_tool else {
            return;
        };
        let stamp = self.store.root().join("gc-stamp");
        let day = std::time::Duration::from_secs(24 * 60 * 60);
        let due = fs::metadata(&stamp)
            .and_then(|m| m.modified())
            .map_or(true, |t| t.elapsed().map_or(true, |e| e > day));
        if !due || fs::write(&stamp, b"").is_err() {
            return;
        }
        let Some(store) = self.store.root().parent() else {
            return;
        };
        let started = std::process::Command::new(tool)
            .args(["gc", "--auto", "--store"])
            .arg(store)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Err(e) = started {
            debug!("cargo-rust: cannot start cleaning the store: {e}");
        }
    }

    /// Starts `cargo rust warm` in the background when restored units are
    /// listed to warm, by this build or by one that stopped warming.
    fn start_warm(&self) {
        let listed = self.warm_listed.load(std::sync::atomic::Ordering::Relaxed)
            || self.warm_dir.as_ref().is_some_and(|dir| {
                fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
            });
        if !listed {
            return;
        }
        let Some(tool) = &self.gc_tool else {
            return;
        };
        let started = std::process::Command::new(tool)
            .arg("warm")
            .arg(self.roots.build())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Err(e) = started {
            debug!("cargo-rust: cannot start warming incremental caches: {e}");
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let index = self.index.get_mut().unwrap();
        if let Err(e) = index.save(&self.index_path, &|_| false) {
            debug!("cargo-rust: cannot save the content index: {e}");
        }
        // 只写这次构建的记录，在锁里并进别的档位、目标同时写的
        let mine = std::mem::take(self.units.get_mut().unwrap());
        let build = self.roots.build().to_path_buf();
        let saved = UnitsLock::acquire(&self.units_path).and_then(|lock| {
            let mut units = lock.load()?;
            units.extend(mine);
            units.retain(|rel, _| build.join(rel).is_dir());
            lock.save(&units)?;
            // 记录落盘之后、放锁之前删日志：别的构建合并日志时也拿着这把锁
            let _ = fs::remove_file(&self.log_path);
            // 登记这个构建目录在用哪些条目，清理共享库时保留；也在锁里写，
            // 别的档位同时结束的构建不会拿旧的记录盖掉新的登记
            let used = CheckoutUse {
                build_dir: build.to_string_lossy().into_owned(),
                checkout: self.roots.checkout().to_string_lossy().into_owned(),
                last_build: self.built_here().built_at,
                entries: units
                    .values()
                    .filter_map(|r| r.entry.as_deref())
                    .filter_map(|e| self.store.relative(Path::new(e)))
                    .collect(),
                volume: volume_of(&build),
            };
            if let Err(e) = self.store.register(&used) {
                debug!("cargo-rust: cannot register the build directory: {e}");
            }
            Ok(())
        });
        match saved {
            Ok(()) => self.start_gc(),
            Err(e) => debug!("cargo-rust: cannot save the unit records: {e}"),
        }
        self.start_warm();
        let report = self.report.get_mut().unwrap();
        report.finished_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if let Ok(report) = serde_json::to_vec_pretty(&*report) {
            if let Some(dir) = self.report_path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let _ = paths::write(&self.report_path, report);
        }
    }
}

/// A unit that may be restored from the store or stored after compiling,
/// prepared when its rustc invocation is.
pub struct UnitShare {
    session: Arc<Session>,
    /// The unit, as `cargo rust why` names it.
    label: String,
    out_dir: PathBuf,
    /// Output files expected from rustc, relative to `out_dir`.
    /// and whether rustc may leave them out (debug info).
    outputs: Vec<(String, bool)>,
    /// The name of rustc's dep-info file in `out_dir`.
    dep_info: String,
    /// For a path package, the files of the package this target may read.
    package_files: Option<(PathBuf, Vec<PathBuf>)>,
    /// Whether the outputs name their own path: a dynamic library records
    /// it as its install name on macOS, which programs linking it load it by.
    names_itself: bool,
}

/// What rustc printed when it built a restored unit, to print again.
pub struct Replay {
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
}

/// A unit about to be compiled or restored.
pub struct Started {
    share: UnitShare,
    pre_key: Key,
    /// Content hashes of the dependency artifacts in the key.
    deps: Vec<String>,
    replay: Option<Replay>,
    /// What rustc printed, when it runs.
    stdout: RefCell<Vec<String>>,
    stderr: RefCell<Vec<String>>,
    /// Held until the unit is stored, see [`Store::lock`].
    _lock: Option<UnitLock>,
    snapshot: Snapshot,
}

impl UnitShare {
    /// Prepares sharing `unit`, if it can be shared, when its rustc
    /// invocation is prepared.
    pub fn plan(
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        force: bool,
        outputs: &[OutputFile],
        out_dir: &Path,
        rustc_dep_info: &Path,
    ) -> CargoResult<Option<UnitShare>> {
        if force
            || !matches!(
                unit.mode,
                CompileMode::Build | CompileMode::Check { .. } | CompileMode::Test
            )
        {
            return Ok(None);
        }
        let Some(session) = Session::get(build_runner)? else {
            return Ok(None);
        };
        if session
            .private_profiles
            .iter()
            .any(|p| p.as_str() == unit.profile.name.as_str())
        {
            let why = format!("the profile `{}` is not shared", unit.profile.name);
            session.compiled(&label(unit), why);
            return Ok(None);
        }
        let mut names = Vec::new();
        for output in outputs {
            match output
                .path
                .strip_prefix(out_dir)
                .ok()
                .and_then(Path::to_str)
            {
                Some(name) => names.push((name.to_owned(), output.flavor == FileFlavor::DebugInfo)),
                None => return Ok(None),
            }
        }
        let Some(dep_info) = rustc_dep_info.file_name().and_then(OsStr::to_str) else {
            return Ok(None);
        };
        let package_files = if unit.pkg.package_id().source_id().is_path() {
            let Ok(files) = crate::sources::path::list_files(&unit.pkg, build_runner.bcx.gctx)
            else {
                return Ok(None);
            };
            let files = files
                .into_iter()
                .filter(|e| e.is_file())
                .map(|e| e.into_path_buf())
                .filter(|f| belongs_to(f, &unit.target, unit.pkg.targets()))
                .collect();
            Some((unit.pkg.root().to_path_buf(), files))
        } else {
            None
        };
        let names_itself = unit
            .target
            .rustc_crate_types()
            .iter()
            .any(|t| matches!(t, CrateType::Dylib | CrateType::Cdylib));
        Ok(Some(UnitShare {
            label: label(unit),
            names_itself,
            session,
            out_dir: out_dir.to_path_buf(),
            outputs: names,
            dep_info: dep_info.to_owned(),
            package_files,
        }))
    }

    /// Run just before rustc would: makes `rustc` emit paths that are the
    /// same in every checkout, then restores the unit from the store if it
    /// holds a build of it from the same inputs. Otherwise, holds the unit's
    /// lock and records its known inputs for [`Started::finish`]. `None` if
    /// the unit cannot be keyed.
    pub fn start(self, rustc: &mut ProcessBuilder) -> Option<Started> {
        for (from, to) in &self.session.remap {
            let mut arg = std::ffi::OsString::from("--remap-path-prefix=");
            arg.push(from);
            arg.push("=");
            arg.push(to);
            rustc.arg(arg);
        }
        let (pre_key, deps, sketch) = match self.pre_key(rustc) {
            Some(k) => k,
            None => {
                self.session
                    .count(|r| *r.not_published.entry("not keyable").or_default() += 1);
                self.session
                    .compiled(&self.label, "its inputs cannot be keyed".to_owned());
                return None;
            }
        };
        let previous = self.swap_sketch(&sketch);
        let mut why = match self.restore(&pre_key, &deps, rustc) {
            Ok(replay) => return Some(self.started(pre_key, deps, Some(replay), None, rustc)),
            Err(why) => why,
        };
        let lock = self.session.store.lock(&pre_key).ok();
        if lock.as_ref().is_some_and(|l| l.waited) {
            // 另一个构建刚编完同一个单元：多半已经入库
            match self.restore(&pre_key, &deps, rustc) {
                Ok(replay) => return Some(self.started(pre_key, deps, Some(replay), None, rustc)),
                Err(again) => why = again,
            }
        }
        if why == NOT_STORED {
            why = self.explain(previous.as_ref(), &sketch);
        }
        self.session.compiled(&self.label, why);
        Some(self.started(pre_key, deps, None, lock, rustc))
    }

    fn started(
        self,
        pre_key: Key,
        deps: Vec<String>,
        replay: Option<Replay>,
        lock: Option<UnitLock>,
        rustc: &ProcessBuilder,
    ) -> Started {
        let mut snapshot = Snapshot::new();
        if replay.is_none() {
            let session = &self.session;
            let known = session.store.known_inputs(&pre_key);
            let listed = session.store.entries(&pre_key);
            let listed = listed
                .iter()
                .flat_map(|e| e.manifest.inputs.iter().map(|i| &i.path));
            for path in known.iter().chain(listed) {
                session.snapshot_add(&mut snapshot, &session.roots.denormalize_path(path));
            }
            if let Some((_, files)) = &self.package_files {
                for file in files {
                    session.snapshot_add(&mut snapshot, file);
                }
            }
            // 构建脚本已经跑完，它的 OUT_DIR 在编译期间不该再变
            if let Some(out_dir) = rustc.get_env("OUT_DIR") {
                for file in walk_files(Path::new(&out_dir)) {
                    session.snapshot_add(&mut snapshot, &file);
                }
            }
        }
        Started {
            share: self,
            pre_key,
            deps,
            replay,
            stdout: RefCell::default(),
            stderr: RefCell::default(),
            _lock: lock,
            snapshot,
        }
    }

    /// The key of the unit before its inputs are known: the rustc
    /// invocation with checkout paths normalized and dependencies replaced
    /// by the content of their artifacts.
    fn pre_key(&self, rustc: &ProcessBuilder) -> Option<(Key, Vec<String>, Sketch)> {
        let session = &self.session;
        let mut deps = Vec::new();
        let mut sketch = Sketch::default();
        let roots = &session.roots;
        let norm = |s: &OsStr| -> Option<String> { Some(roots.normalize(s.to_str()?)) };
        let mut h = KeyHasher::new("cargo-rust unit");
        h.str(&session.rustc_version);
        let mut toolchain = KeyHasher::new("toolchain");
        toolchain.str(&session.rustc_version);

        let program = Path::new(rustc.get_program());
        h.str(&norm(program.as_os_str())?);
        toolchain.str(&norm(program.as_os_str())?);
        if let Some((key, _)) = session.hash(program) {
            h.key(&key);
            toolchain.key(&key);
        }
        sketch.toolchain = toolchain.finish().to_hex();
        if let Some(cwd) = rustc.get_cwd() {
            h.str(&norm(cwd.as_os_str())?);
        }

        let args = rustc
            .get_args()
            .map(|a| a.to_str())
            .collect::<Option<Vec<&str>>>()?;
        // 参数和环境变量单独记一份：依赖和源文件的内容另外记
        let mut flags = KeyHasher::new("flags");
        for arg in args.iter().filter(|a| !a.starts_with("--diagnostic-width")) {
            flags.str(&roots.normalize(arg));
        }
        for (name, value) in rustc.get_envs() {
            if !VOLATILE_ENV.contains(&name.as_str()) {
                flags.str(name);
                flags.str(&value.as_deref().and_then(norm).unwrap_or_default());
            }
        }
        sketch.flags = flags.finish().to_hex();
        let links = args.windows(2).any(|w| {
            w[0] == "--crate-type"
                && matches!(
                    w[1],
                    "bin" | "dylib" | "cdylib" | "staticlib" | "proc-macro"
                )
        }) || args.contains(&"--test");
        let mut native_dirs = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let arg = args[i];
            let value = args.get(i + 1).copied();
            i += 1;
            if arg.starts_with("--diagnostic-width") {
                continue;
            }
            h.str(&roots.normalize(arg));
            match (arg, value) {
                ("--extern", Some(v)) => {
                    i += 1;
                    // `[opts:]name=path`；只有名字没有路径时照原样计入
                    match v.split_once('=') {
                        Some((name, path)) => {
                            let key = session.hash(Path::new(path))?.0;
                            h.str(name).key(&key);
                            deps.push(key.to_hex());
                            sketch.deps.insert(name.to_owned(), key.to_hex());
                        }
                        None => {
                            h.str(v);
                        }
                    }
                }
                ("-L", Some(v)) => {
                    i += 1;
                    h.str(&roots.normalize(v));
                    match v.split_once('=') {
                        Some(("dependency", dir)) => {
                            for (name, key) in self.artifacts(Path::new(dir), links)? {
                                h.str(&name).key(&key);
                                deps.push(key.to_hex());
                                sketch.deps.insert(name, key.to_hex());
                            }
                        }
                        Some(("native" | "all", dir)) => native_dirs.push(PathBuf::from(dir)),
                        Some(_) => {}
                        None => native_dirs.push(PathBuf::from(v)),
                    }
                }
                ("-l", Some(v)) => {
                    i += 1;
                    h.str(v);
                    // 构建脚本编出来的静态库会被打进 rlib：按内容计入
                    let name = v.rsplit_once('=').map_or(v, |(_, n)| n);
                    let name = name.split_once(':').map_or(name, |(n, _)| n);
                    if let Some(key) = self.native_lib(&native_dirs, name) {
                        h.key(&key);
                    }
                }
                ("-C", Some(v)) => {
                    i += 1;
                    h.str(&roots.normalize(v));
                    self.hash_link_arg(&mut h, v);
                }
                ("--target", Some(v)) => {
                    i += 1;
                    h.str(&roots.normalize(v));
                    if let Some((key, _)) = session.hash(Path::new(v)) {
                        h.key(&key);
                    }
                }
                _ => {
                    if let Some(c) = arg.strip_prefix("-C") {
                        self.hash_link_arg(&mut h, c);
                    }
                }
            }
        }

        for (name, value) in rustc.get_envs() {
            if VOLATILE_ENV.contains(&name.as_str()) {
                continue;
            }
            h.str(name);
            match value {
                Some(v) => h.str(&norm(v)?),
                None => h.str("\u{0}unset"),
            };
        }
        let env_names = RUSTC_ENV.iter().chain(links.then_some(&"PATH"));
        for name in env_names {
            if rustc.get_envs().contains_key(*name) {
                continue;
            }
            h.str(name);
            match rustc.get_env(name) {
                Some(v) => h.str(&norm(&v)?),
                None => h.str("\u{0}unset"),
            };
        }

        if let Some((root, files)) = &self.package_files {
            for file in files {
                let rel = file.strip_prefix(root).unwrap_or(file).to_str()?;
                h.str(&rel.replace('\\', "/"));
                let state = match session.hash(file) {
                    Some((key, _)) => {
                        h.key(&key);
                        key.to_hex()
                    }
                    None => {
                        h.str("\u{0}missing");
                        "missing".to_owned()
                    }
                };
                sketch.files.insert(rel.replace('\\', "/"), state);
            }
        }
        deps.sort();
        deps.dedup();
        Some((h.finish(), deps, sketch))
    }

    /// Keeps `sketch` in the unit's directory; the one kept by the last
    /// build of the unit.
    fn swap_sketch(&self, sketch: &Sketch) -> Option<Sketch> {
        let path = self.out_dir.parent()?.join(SKETCH);
        let previous = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        if let Ok(bytes) = serde_json::to_vec(sketch) {
            let _ = paths::write(&path, bytes);
        }
        previous
    }

    /// Why nothing stored matched, from what changed since the last build
    /// of the unit here.
    fn explain(&self, old: Option<&Sketch>, new: &Sketch) -> String {
        let Some(old) = old else {
            return format!("{NOT_STORED}; first build of it here");
        };
        let mut why = Vec::new();
        if old.toolchain != new.toolchain {
            why.push("the toolchain changed".to_owned());
        }
        let root = self.package_files.as_ref().map(|(root, _)| root.as_path());
        let shown = |rel: &String| match root {
            Some(root) => {
                let path = root.join(rel);
                path.strip_prefix(self.session.roots.checkout())
                    .unwrap_or(&path)
                    .display()
                    .to_string()
            }
            None => rel.clone(),
        };
        let files: Vec<String> = new
            .files
            .iter()
            .filter(|(rel, state)| old.files.get(*rel) != Some(state))
            .map(|(rel, _)| rel)
            .chain(old.files.keys().filter(|rel| !new.files.contains_key(*rel)))
            .map(shown)
            .collect();
        if !files.is_empty() {
            why.push(format!("{} changed", listed(&files)));
        }
        let mut deps: Vec<String> = new
            .deps
            .iter()
            .filter(|(name, key)| old.deps.get(*name) != Some(key))
            .map(|(name, _)| crate_of(name).to_owned())
            .collect();
        deps.sort();
        deps.dedup();
        match deps.len() {
            0 => {}
            1 => why.push(format!("its dependency {} changed", listed(&deps))),
            _ => why.push(format!("its dependencies {} changed", listed(&deps))),
        }
        if old.flags != new.flags {
            why.push("its flags or environment changed".to_owned());
        }
        if why.is_empty() {
            NOT_STORED.to_owned()
        } else {
            why.join("; ")
        }
    }

    /// The artifacts of a dependency unit in `dir` and their content. A
    /// unit that does not link reads the metadata of its dependencies, so
    /// their `.rlib`, possibly still being written, is left out.
    fn artifacts(&self, dir: &Path, links: bool) -> Option<Vec<(String, Key)>> {
        let mut out = Vec::new();
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(OsStr::to_str).unwrap_or("");
            let wanted = match ext {
                "rmeta" => true,
                "rlib" | "so" | "dylib" | "dll" | "a" | "lib" => links,
                _ => false,
            };
            if !wanted {
                continue;
            }
            let name = path.file_name()?.to_str()?.to_owned();
            out.push((name, self.session.hash(&path)?.0));
        }
        out.sort();
        Some(out)
    }

    /// The content of native library `name` when it is found in one of
    /// `dirs` inside the checkout or build directory; system libraries are
    /// left to the toolchain's identity.
    fn native_lib(&self, dirs: &[PathBuf], name: &str) -> Option<Key> {
        let roots = &self.session.roots;
        let candidates = [
            format!("lib{name}.a"),
            format!("{name}.lib"),
            format!("lib{name}.dylib"),
            format!("lib{name}.so"),
            format!("{name}.dll"),
        ];
        for dir in dirs {
            if !dir.starts_with(roots.checkout()) && !dir.starts_with(roots.build()) {
                continue;
            }
            for file in &candidates {
                if let Some((key, _)) = self.session.hash(&dir.join(file)) {
                    return Some(key);
                }
            }
        }
        None
    }

    /// Hashes the content of files named by `-C link-arg(s)=`.
    fn hash_link_arg(&self, h: &mut KeyHasher, codegen: &str) {
        let Some((opt, value)) = codegen.split_once('=') else {
            return;
        };
        if opt == "linker" {
            if let Some((key, _)) = self.session.hash(Path::new(value)) {
                h.key(&key);
            }
            return;
        }
        if !matches!(opt, "link-arg" | "link-args") {
            return;
        }
        for token in value.split_whitespace() {
            let path = Path::new(token);
            if path.is_absolute() {
                if let Some((key, _)) = self.session.hash(path) {
                    h.key(&key);
                }
            }
        }
    }

    /// Restores the newest entry of `pre_key` whose inputs match this
    /// checkout; why none did, otherwise.
    fn restore(
        &self,
        pre_key: &Key,
        deps: &[String],
        rustc: &ProcessBuilder,
    ) -> Result<Replay, String> {
        let session = &self.session;
        // 最新那个条目为什么对不上，最能说明这次为什么要编
        let mut miss = None;
        for entry in session.store.entries(pre_key) {
            if let Err(why) = self.verify(&entry, rustc) {
                miss.get_or_insert(why);
                continue;
            }
            let m = &entry.manifest;
            let outputs = m
                .files
                .iter()
                .filter(|(name, _)| m.dep_info.as_ref() != Some(name));
            let record = UnitRecord {
                outputs: outputs.cloned().collect(),
                deps: deps.to_vec(),
                entry: Some(entry.dir.to_string_lossy().into_owned()),
                provenance: m.provenance.clone(),
                origin: Origin::Restored(session.store.id().to_owned()),
            };
            // 记不下来源就不恢复：清库后找不到它，会一直用下去
            if !session.record(&self.out_dir, record) {
                return Err("where it would come from cannot be recorded".to_owned());
            }
            // 标记刚用过：清理共享库时跳过最近用过的条目
            session.store.mark_used(&entry.dir);
            match self.restore_entry(&entry) {
                Ok(replay) => {
                    session.count(|r| r.restored += 1);
                    debug!("cargo-rust: restored {}", entry.dir.display());
                    self.list_warm(&entry, rustc);
                    return Ok(replay);
                }
                Err(e) => {
                    // 换下一个条目；都不行就照常编译，rustc 会覆盖恢复了一半的文件
                    debug!("cargo-rust: cannot restore {}: {e}", entry.dir.display());
                    miss.get_or_insert_with(|| "the stored build cannot be restored".to_owned());
                }
            }
        }
        Err(miss.unwrap_or_else(|| NOT_STORED.to_owned()))
    }

    /// Lists a unit just restored from `entry` to be compiled again in the
    /// background, when rustc compiles it incrementally: it comes without
    /// its incremental cache, see [`cargo_rust_store::warm`].
    fn list_warm(&self, entry: &Entry, rustc: &ProcessBuilder) {
        let session = &self.session;
        let Some(dir) = &session.warm_dir else {
            return;
        };
        let args: Option<Vec<String>> = rustc
            .get_args()
            .map(|a| a.to_str().map(str::to_owned))
            .collect();
        let Some(args) = args else {
            return;
        };
        // 经过 wrapper 的、链接参数或输出路径自定的，可能写到输出目录以外：不预热
        if Path::new(rustc.get_program()) != session.rustc_path {
            return;
        }
        let names_paths = |kinds: &str| kinds.split(',').any(|k| k.contains('='));
        let writes_elsewhere = |(i, a): (usize, &String)| {
            a == "-o"
                || a.contains("link-arg")
                || a.contains("save-temps")
                || a.strip_prefix("--emit=").is_some_and(names_paths)
                || (a == "--emit" && args.get(i + 1).is_some_and(|k| names_paths(k)))
        };
        if args.iter().enumerate().any(writes_elsewhere) {
            return;
        }
        let mut incremental = false;
        let mut links = false;
        for (i, arg) in args.iter().enumerate() {
            let codegen = match arg.strip_prefix("-C") {
                Some("") => args.get(i + 1).map(String::as_str),
                other => other,
            };
            incremental |= codegen.is_some_and(|c| c.starts_with("incremental="));
            // 只检查不生成代码的单元（check、clippy）不预热：再编一次也便宜
            links |= arg
                .strip_prefix("--emit=")
                .is_some_and(|kinds| kinds.split(',').any(|k| k == "link"));
        }
        if !incremental || !links {
            return;
        }
        let mut env: Vec<(String, Option<String>)> = session
            .rustup_env
            .iter()
            .filter(|(name, _)| !rustc.get_envs().contains_key(name))
            .cloned()
            .collect();
        for (name, value) in rustc.get_envs() {
            if VOLATILE_ENV.contains(&name.as_str()) {
                continue;
            }
            let value = match value {
                Some(v) => match v.to_str() {
                    Some(s) => Some(s.to_owned()),
                    None => return,
                },
                None => None,
            };
            env.push((name.clone(), value));
        }
        let m = &entry.manifest;
        let mut outputs = Vec::new();
        for (name, _) in &m.files {
            if m.dep_info.as_ref() == Some(name) {
                continue;
            }
            let path = self.out_dir.join(name);
            let (Some(p), Some((s, n))) = (path.to_str(), WarmUnit::mtime(&path)) else {
                return;
            };
            outputs.push((p.to_owned(), s, n));
        }
        let Some(program) = rustc.get_program().to_str() else {
            return;
        };
        // 预热要拿 cargo 构建时拿的那把锁：它在档位目录里，输出目录的上级
        let build = session.roots.build();
        let lock = self
            .out_dir
            .ancestors()
            .take_while(|dir| dir.starts_with(build))
            .map(|dir| dir.join(".cargo-build-lock"))
            .find(|lock| lock.is_file());
        let Some(lock) = lock.as_deref().and_then(Path::to_str) else {
            return;
        };
        let unit = WarmUnit {
            program: program.to_owned(),
            args,
            env,
            cwd: rustc.get_cwd().and_then(Path::to_str).map(str::to_owned),
            outputs,
            lock: lock.to_owned(),
        };
        let Some(name) = self
            .out_dir
            .strip_prefix(session.roots.build())
            .ok()
            .and_then(Path::to_str)
            .map(|rel| rel.replace(['/', '\\', ':'], "_"))
        else {
            return;
        };
        match unit.write(dir, &name) {
            Ok(()) => session
                .warm_listed
                .store(true, std::sync::atomic::Ordering::Relaxed),
            Err(e) => debug!("cargo-rust: cannot list {name} to warm: {e}"),
        }
    }

    /// Whether every input `entry` lists has the same content here, and
    /// every environment variable it read the same value.
    fn verify(&self, entry: &Entry, rustc: &ProcessBuilder) -> Result<(), String> {
        let session = &self.session;
        let m = &entry.manifest;
        if let Some(bound) = &m.bound {
            if Path::new(bound) != session.roots.checkout() {
                return Err("the stored build names another checkout's path".to_owned());
            }
        }
        for input in &m.inputs {
            let path = session.roots.denormalize_path(&input.path);
            let same = match &input.hash {
                None => path.exists(),
                Some(hex) => session
                    .hash(&path)
                    .is_some_and(|(key, _)| key.to_hex() == *hex),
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
            let now = match rustc.get_env(name) {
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

    /// Clones the files of `entry` into the output directory, checking each
    /// against the content hash the entry lists, so a damaged entry is
    /// never used.
    fn restore_entry(&self, entry: &Entry) -> io::Result<Replay> {
        let session = &self.session;
        let m = &entry.manifest;
        let differs = |name: &str| io::Error::other(format!("`{name}` differs from its hash"));
        for (name, hex) in &m.files {
            if m.dep_info.as_deref() == Some(name.as_str()) {
                continue;
            }
            let dst = self.out_dir.join(name);
            entry.restore_file(name, &dst)?;
            // 恢复出来的产物要比它依赖的产物新，否则下次构建会判过期
            filetime::set_file_mtime(&dst, FileTime::now())?;
            // 读一遍克隆出来的字节核对哈希（不查内容索引），再记进索引，下游算键时不用再读
            let stat = Stat::of(&dst)?;
            let (key, hashed_at) = read_file(&dst, &stat)?;
            if key.to_hex() != *hex {
                return Err(differs(name));
            }
            session
                .index
                .lock()
                .unwrap()
                .remember(&dst, stat, key, hashed_at);
        }
        if let Some(name) = &m.dep_info {
            let bytes = fs::read(entry.file(name))?;
            let listed = m.files.iter().find(|(n, _)| n == name).map(|(_, h)| h);
            if listed != Some(&hash_bytes(&bytes).to_hex()) {
                return Err(differs(name));
            }
            let text = String::from_utf8(bytes).map_err(io::Error::other)?;
            fs::write(self.out_dir.join(name), session.roots.denormalize(&text))?;
        }
        let lines = |v: &[String]| v.iter().map(|l| session.roots.denormalize(l)).collect();
        Ok(Replay {
            stdout: lines(&m.stdout),
            stderr: lines(&m.stderr),
        })
    }
}

/// Puts back the outputs a killed `cargo rust warm` left aside in one of
/// the profile directories of this build, see [`cargo_rust_store::warm`].
/// Called once cargo holds the locks of those directories, so no `warm` is
/// between moving outputs aside and putting them back there, and before it
/// checks which units are fresh. When they can be neither put back nor
/// removed, the build stops: what rustc left must not be taken for fresh.
/// Those of another profile are left to its builds, or to the next `warm`.
pub fn recover_warm(build_runner: &BuildRunner<'_, '_>) -> CargoResult<()> {
    let bcx = build_runner.bcx;
    let build = bcx.ws.build_dir().into_path_unlocked();
    let path = build.join("cargo-rust").join("warm-journal");
    let Some(journal) = Journal::read(&path) else {
        return Ok(());
    };
    let lock = Path::new(&journal.lock);
    if !profile_dirs(bcx)
        .iter()
        .any(|d| build.join(d).join(".cargo-build-lock") == lock)
    {
        return Ok(());
    }
    // 放不回去就把这个单元的输出全删掉，让它重编
    if !journal.recover(&path) && !journal.discard(&path) {
        anyhow::bail!(
            "cargo-rust: cannot put back, nor remove, the outputs a background \
             `cargo rust warm` moved aside in `{}`; remove that directory and build again",
            journal.out_dir.display()
        );
    }
    Ok(())
}

/// The profile directories of this build, relative to the build directory.
fn profile_dirs(bcx: &BuildContext<'_, '_>) -> Vec<String> {
    let profile = bcx.profiles.get_dir_name();
    let mut dirs = vec![profile.to_string()];
    for kind in &bcx.all_kinds {
        if !kind.is_host() {
            dirs.push(format!("{}/{profile}", bcx.target_data.short_name(kind)));
        }
    }
    dirs
}

/// Marks the directory of `unit` used by this build, fresh or not:
/// `cargo rust gc` removes the unit directories of a build directory that
/// no build used for a while.
pub fn mark_used(build_runner: &BuildRunner<'_, '_>, unit: &Unit) {
    // 不经过 Session：没有单元要编的构建里没人一直拿着它，每次取都会新建再落盘
    if !build_runner.bcx.gctx.cli_unstable().build_dir_new_layout {
        return;
    }
    let lock = build_runner.files().build_unit_lock(unit);
    if let Some(dir) = lock.parent() {
        // 还没编过的单元目录不存在，编的时候自然是新的
        let _ = filetime::set_file_mtime(dir, FileTime::now());
    }
}

/// Runs rustc for a unit like [`Executor::exec`], through the unit's
/// [`Started`] if it has one: prints what rustc printed for a restored unit
/// instead of running it, and records what it prints otherwise.
pub fn runner<'a>(started: Option<&'a Started>, inner: &'a dyn Executor) -> Runner<'a> {
    Runner { started, inner }
}

pub struct Runner<'a> {
    started: Option<&'a Started>,
    inner: &'a dyn Executor,
}

impl Runner<'_> {
    pub fn exec(
        &self,
        cmd: &ProcessBuilder,
        id: PackageId,
        target: &Target,
        mode: CompileMode,
        on_stdout_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        on_stderr_line: &mut dyn FnMut(&str) -> CargoResult<()>,
    ) -> CargoResult<()> {
        let Some(started) = self.started else {
            return self
                .inner
                .exec(cmd, id, target, mode, on_stdout_line, on_stderr_line);
        };
        if let Some(replay) = &started.replay {
            replay.stdout.iter().try_for_each(|l| on_stdout_line(l))?;
            return replay.stderr.iter().try_for_each(|l| on_stderr_line(l));
        }
        self.inner.exec(
            cmd,
            id,
            target,
            mode,
            &mut |line| {
                started.stdout.borrow_mut().push(line.to_owned());
                on_stdout_line(line)
            },
            &mut |line| {
                started.stderr.borrow_mut().push(line.to_owned());
                on_stderr_line(line)
            },
        )
    }
}

impl Started {
    /// Whether the unit was restored from the store, so rustc does not run.
    pub fn restored(&self) -> bool {
        self.replay.is_some()
    }

    /// Stores the unit after rustc built it successfully. Never fails the
    /// build: a unit that cannot be stored is only compiled again elsewhere.
    pub fn finish(self, cwd: &Path) {
        if self.restored() {
            return;
        }
        let session = Arc::clone(&self.share.session);
        let out_dir = self.share.out_dir.clone();
        let outputs = self.share.outputs.clone();
        let deps = self.deps.clone();
        let stdout = self.stdout.take();
        let stderr = self.stderr.take();
        let reason = match self.publish(cwd, stdout, stderr) {
            Ok(Ok((record, new))) => {
                if new {
                    session.count(|r| r.published += 1);
                } else {
                    session.count(|r| *r.not_published.entry("already stored").or_default() += 1);
                }
                session.record(&out_dir, record);
                return;
            }
            Ok(Err(reason)) => reason,
            Err(e) => {
                debug!("cargo-rust: cannot store a unit: {e}");
                "error"
            }
        };
        session.count(|r| *r.not_published.entry(reason).or_default() += 1);
        let outputs = outputs
            .iter()
            .filter_map(|(name, _)| {
                Some((name.clone(), session.hash(&out_dir.join(name))?.0.to_hex()))
            })
            .collect();
        let provenance = session.built_here();
        session.record(
            &out_dir,
            UnitRecord {
                outputs,
                deps,
                entry: None,
                provenance,
                origin: Origin::Compiled,
            },
        );
    }

    /// Whether one of the unit's outputs holds `text`.
    fn outputs_contain(&self, text: &str) -> bool {
        let share = &self.share;
        share.outputs.iter().any(|(name, _)| {
            fs::read(share.out_dir.join(name))
                .is_ok_and(|bytes| memchr::memmem::find(&bytes, text.as_bytes()).is_some())
        })
    }

    /// The unit's record once stored, or why it is not stored.
    fn publish(
        self,
        cwd: &Path,
        stdout: Vec<String>,
        stderr: Vec<String>,
    ) -> CargoResult<Result<(UnitRecord, bool), &'static str>> {
        let share = &self.share;
        let session = &share.session;
        let roots = &session.roots;
        let dep_info_path = share.out_dir.join(&share.dep_info);
        if !dep_info_path.exists() {
            return Ok(Err("no dep-info"));
        }
        let info = fingerprint::parse_rustc_dep_info(&dep_info_path)?;

        let mut inputs = Vec::new();
        let mut seen = Vec::new();
        let mut first_seen = false;
        let mut changed = false;
        let mut files = info.files.keys().collect::<Vec<_>>();
        files.sort();
        for file in files {
            let path = paths::normalize_path(&cwd.join(file));
            let Some(spelled) = path.to_str() else {
                return Ok(Err("non-UTF-8 path"));
            };
            let normalized = roots.normalize(spelled);
            if session.is_immutable(&path) {
                inputs.push(Input {
                    path: normalized,
                    hash: None,
                });
                continue;
            }
            seen.push(normalized.clone());
            if !self.snapshot.covers(&path) {
                first_seen = true;
                continue;
            }
            match session.hash(&path) {
                Some((key, stat)) if Some(stat) == self.snapshot.stat(&path) => {
                    inputs.push(Input {
                        path: normalized,
                        hash: Some(key.to_hex()),
                    })
                }
                _ => changed = true,
            }
        }
        // 下次编译前就能把这些输入记下来，那时编出的产物才能入库
        session.store.remember_inputs(&self.pre_key, &seen)?;
        if first_seen {
            return Ok(Err("inputs seen for the first time"));
        }
        if changed {
            return Ok(Err("inputs changed while compiling"));
        }
        if let Some(path) = self.snapshot.changed() {
            debug!("cargo-rust: {} changed while compiling", path.display());
            return Ok(Err("inputs changed while compiling"));
        }

        // 过程宏的 dylib 也带着自己的路径，但 rustc 按文件路径加载它，不必绑定
        let mut bound = share
            .names_itself
            .then(|| roots.checkout().to_string_lossy().into_owned());
        let mut env = Vec::new();
        for (name, value) in &info.env {
            // 读到的路径真写进了产物（`env!` 当字符串用），产物只对这个副本有效；
            // 只在编译期拼 `include!` 路径用的不算，读到的文件已按内容核对
            let binds = value
                .as_deref()
                .is_some_and(|v| roots.normalize(v) != v && self.outputs_contain(v));
            if binds {
                bound = Some(roots.checkout().to_string_lossy().into_owned());
            }
            env.push((name.clone(), value.as_deref().map(|v| roots.normalize(v))));
        }

        let staging = session.store.stage()?;
        let mut stored = Vec::new();
        for (name, optional) in &share.outputs {
            let path = share.out_dir.join(name);
            if path.is_dir() {
                // 目录形式的调试信息（.dSYM）这一版不入库
                staging.discard();
                return Ok(Err("debug info is a directory"));
            }
            match session.hash(&path) {
                Some((key, _)) => {
                    staging.add_file(name, &path)?;
                    stored.push((name.clone(), key.to_hex()));
                }
                // 调试信息只在开了 debuginfo 时才有
                None if *optional => {}
                None => {
                    staging.discard();
                    return Ok(Err("an output is missing"));
                }
            }
        }
        let outputs = stored.clone();
        let text = roots.normalize(&paths::read(&dep_info_path)?);
        staging.add_bytes(&share.dep_info, text.as_bytes())?;
        stored.push((share.dep_info.clone(), hash_bytes(text.as_bytes()).to_hex()));

        let lines = |v: Vec<String>| v.into_iter().map(|l| roots.normalize(&l)).collect();
        let manifest = Manifest {
            format: cargo_rust_store::FORMAT,
            pre_key: self.pre_key.to_hex(),
            inputs,
            env,
            bound,
            files: stored,
            dep_info: Some(share.dep_info.clone()),
            stdout: lines(stdout),
            stderr: lines(stderr),
            provenance: session.built_here(),
        };
        let (dir, new) = session.store.publish(staging, &manifest)?;
        debug!("cargo-rust: stored {} (new: {new})", dir.display());
        let record = UnitRecord {
            outputs,
            deps: self.deps.clone(),
            entry: Some(dir.to_string_lossy().into_owned()),
            provenance: manifest.provenance,
            origin: Origin::Compiled,
        };
        Ok(Ok((record, new)))
    }
}

/// Whether `file` of a package may be read when compiling `target`: not
/// another target's root file, nor in the directory of another target's
/// root unless `target`'s root is in it too (`src/` holds both
/// `src/main.rs` and `src/lib.rs`). Only narrows what an edit invalidates:
/// files left out are still verified when rustc reports reading them.
fn belongs_to(file: &Path, target: &Target, targets: &[Target]) -> bool {
    let Some(own) = target.src_path().path() else {
        return true;
    };
    let own_dir = own.parent().unwrap_or(own);
    for other in targets {
        let Some(root) = other.src_path().path() else {
            continue;
        };
        if root == own {
            continue;
        }
        if file == root {
            return false;
        }
        let dir = root.parent().unwrap_or(root);
        if !own_dir.starts_with(dir) && file.starts_with(dir) {
            return false;
        }
    }
    true
}

/// The store the workspace at `ws_root` shares units through, and the
/// configuration; `None` when sharing is turned off.
fn configured_store(
    gctx: &GlobalContext,
    ws_root: &Path,
    honor_off: bool,
) -> CargoResult<Option<(PathBuf, Config)>> {
    let switch = gctx.get_env_os("CARGO_RUST");
    if honor_off && switch.as_ref().is_some_and(|v| *v == "0") {
        return Ok(None);
    }
    // Cargo 自己的测试沙箱里默认不共享，测试要共享时设 `CARGO_RUST=1`
    if gctx.get_env_os("__CARGO_TEST_ROOT").is_some() && switch.is_none_or(|v| v != "1") {
        return Ok(None);
    }
    let config = gctx
        .get::<Option<Config>>(["cargo-rust"])?
        .unwrap_or_default();
    if config.enabled == Some(false) {
        return Ok(None);
    }
    let dir = match &config.store {
        Some(dir) => dir.resolve_path(gctx),
        None => match git_common_dir(ws_root) {
            Some(git) => git.join("cargo-rust"),
            None => return Ok(None),
        },
    };
    Ok(Some((dir, config)))
}

/// The checkout root: the nearest directory holding the workspace, the path
/// dependencies every member declares and the path packages of the resolve,
/// compared as written, without resolving links. The declared ones make it
/// the same when `-p` leaves a member and its dependencies out of the
/// resolve; a path package only reached through such a dependency is the
/// exception.
fn checkout_root(bcx: &BuildContext<'_, '_>) -> Option<PathBuf> {
    let mut checkout = bcx.ws.root().to_path_buf();
    let declared = bcx
        .ws
        .members()
        .flat_map(|m| m.dependencies().iter().map(|d| d.source_id()));
    let resolved = bcx.packages.package_ids().map(|id| id.source_id());
    for source in declared.chain(resolved) {
        if !source.is_path() {
            continue;
        }
        let Ok(root) = source.url().to_file_path() else {
            continue;
        };
        while !root.starts_with(&checkout) {
            checkout = checkout.parent()?.to_path_buf();
        }
    }
    // 一路退到根目录说明路径依赖散在各处，不算一个副本
    checkout.parent().is_some().then_some(checkout)
}

/// The directory path packages are hashed relative to in their metadata
/// (`-C metadata`, unit directory names). Cargo hashes the path of a
/// package outside the workspace in full, so a sibling repository gets
/// other metadata in every checkout, and so does everything depending on
/// it. With a store configured, the checkout root is used instead; this
/// depends on the configuration only, not on `CARGO_RUST=0`, so every
/// command of a checkout agrees.
///
/// Called before cargo checks which units are fresh, so it also makes
/// cargo rebuild the units restored from a store that is gone, see
/// [`forget_stale_restores`]. The root is found by [`checkout_root`], with
/// its exception.
pub fn metadata_root(bcx: &BuildContext<'_, '_>) -> PathBuf {
    let ws_root = bcx.ws.root();
    if let Some((ws, root)) = &*METADATA_ROOT.lock().unwrap() {
        if ws == ws_root {
            return root.clone();
        }
    }
    let store = match configured_store(bcx.gctx, ws_root, false) {
        Ok(Some((dir, _))) if bcx.gctx.cli_unstable().build_dir_new_layout => Some(dir),
        _ => None,
    };
    // 共享关了也查：不再有库可核，从库恢复来的单元都要重来
    forget_stale_restores(bcx, store.as_deref());
    let root = store
        .and_then(|_| checkout_root(bcx))
        .unwrap_or_else(|| ws_root.to_path_buf());
    *METADATA_ROOT.lock().unwrap() = Some((ws_root.to_path_buf(), root.clone()));
    root
}

static METADATA_ROOT: Mutex<Option<(PathBuf, PathBuf)>> = Mutex::new(None);

/// Adds the units of a restore log, see [`Session::record`], to `units`.
/// Called holding the lock of the records, which writing a log takes too.
/// A last line written in part is skipped: its unit was not restored.
/// `Some(true)` when every line was read, `Some(false)` when only some
/// were, `None` when the log cannot be read: it is kept to be read later.
fn merge_log(log: &Path, units: &mut Units) -> Option<bool> {
    let text = fs::read_to_string(log).ok()?;
    let mut whole = true;
    for line in text.split_inclusive('\n') {
        let Some(line) = line.strip_suffix('\n') else {
            continue;
        };
        match serde_json::from_str::<(String, UnitRecord)>(line) {
            Ok((rel, record)) => {
                units.insert(rel, record);
            }
            Err(_) => whole = false,
        }
    }
    Some(whole)
}

/// Removes the outputs of the units of this build directory restored from a
/// store that is gone (emptied by `cargo rust clear`, of an older format, or
/// no longer configured), so cargo restores them again or compiles them.
/// Units recorded before origins were, that came from a store, are treated
/// alike. Only the units of the profile and targets of this build are
/// looked at: cargo lets builds of others run alongside. A unit whose
/// outputs cannot all be removed keeps its record, to be tried again by the
/// next build, and is used as it is, with a warning.
fn forget_stale_restores(bcx: &BuildContext<'_, '_>, store_dir: Option<&Path>) {
    let build = bcx.ws.build_dir().into_path_unlocked();
    let private = build.join("cargo-rust");
    let path = private.join("units.json");
    // 中断的构建留下的恢复日志（见 `Session::record`）也要看
    let logs: Vec<PathBuf> = fs::read_dir(&private)
        .map(|d| {
            d.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|n| n.starts_with("units-") && n.ends_with(".log"))
                })
                .collect()
        })
        .unwrap_or_default();
    // 只动这次构建的档位、目标目录：别的档位可能正在并行构建，由它自己的构建来清
    let dirs = profile_dirs(bcx);
    if let Some(store) = store_dir
        .filter(|d| d.exists())
        .and_then(|d| Store::open(d).ok())
    {
        store.touch(&build);
    }
    if (!path.exists() && logs.is_empty()) || bcx.gctx.cli_unstable().fine_grain_locking {
        return;
    }
    let current = store_dir.and_then(Store::id_of);
    // 这几个档位上次核对之后库没换、也没有中断留下的日志：记录里不会有过期的，
    // 不必读整份记录。按档位分开记：别的档位换库后还没核对过
    let checked = private.join(format!(
        "checked-{}",
        dirs.join("+").replace(['/', '\\'], "_")
    ));
    let stamp = current.as_deref().unwrap_or("none");
    if logs.is_empty() && fs::read_to_string(&checked).is_ok_and(|s| s == stamp) {
        return;
    }
    let ours = |rel: &str| {
        dirs.iter().any(|d| {
            rel.strip_prefix(d.as_str())
                .is_some_and(|r| r.starts_with('/'))
        })
    };
    let mut unread = Vec::new();
    let kept = UnitsLock::acquire(&path).and_then(|lock| {
        let mut units = lock.load()?;
        let (mut merged, mut partly) = (Vec::new(), Vec::new());
        for log in &logs {
            match merge_log(log, &mut units) {
                Some(true) => merged.push(log),
                Some(false) => partly.push(log),
                None => unread.push(log.display().to_string()),
            }
        }
        let mut kept = Vec::new();
        let before = units.len();
        units.retain(|rel, record| {
            if !ours(rel) {
                return true;
            }
            let stale = match &record.origin {
                Origin::Compiled => false,
                Origin::Restored(id) => current.as_ref() != Some(id),
                Origin::Unknown => record.entry.is_some(),
            };
            if !stale {
                return true;
            }
            debug!("cargo-rust: forgetting {rel}, restored from a store that is gone");
            let mut removed = true;
            for (name, _) in &record.outputs {
                match fs::remove_file(build.join(rel).join(name)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => removed = false,
                }
            }
            if !removed {
                kept.push(rel.clone());
            }
            !removed
        });
        // 没并日志、没忘掉什么：不重写记录
        if !logs.is_empty() || units.len() != before {
            lock.save(&units)?;
        }
        if kept.is_empty() {
            let _ = fs::write(&checked, stamp);
        }
        // 记录落盘之后才删日志；只读出一部分的日志改名留着查，不再合并第二次：
        // 否则里面的旧记录每次都会盖掉之后的新记录
        for log in merged {
            let _ = fs::remove_file(log);
        }
        for log in partly {
            // 改不了名就删掉：留着会被再合并一次
            if fs::rename(log, log.with_extension("log.unreadable")).is_err() {
                let _ = fs::remove_file(log);
            }
            unread.push(log.display().to_string());
        }
        Ok(kept)
    });
    if !unread.is_empty() {
        let _ = bcx.gctx.shell().warn(format!(
            "cargo-rust: cannot read all of the restore log `{}`; the units on the lines that \
             cannot be read may not be rebuilt when their store is emptied",
            unread[0]
        ));
    }
    let msg = match kept {
        Ok(kept) if kept.is_empty() => return,
        Ok(kept) => format!(
            "cargo-rust: cannot remove the outputs of {} units restored from a store that is \
             gone, they are used as they are (first: `{}`)",
            kept.len(),
            kept[0]
        ),
        Err(e) => format!("cargo-rust: cannot check the units restored from a store: {e}"),
    };
    let _ = bcx.gctx.shell().warn(msg);
}

/// [`metadata_root`] as computed for the build of the workspace at
/// `ws_root`, where the build context is out of reach; computing the
/// metadata of the build's units comes first.
pub fn metadata_root_of(ws_root: &Path) -> PathBuf {
    match &*METADATA_ROOT.lock().unwrap() {
        Some((ws, root)) if ws == ws_root => root.clone(),
        _ => ws_root.to_path_buf(),
    }
}

/// Run at the end of `cargo clean`, which only removes this checkout's
/// build directory: says the store was kept, and how to build from scratch.
pub fn note_after_clean(ws: &Workspace<'_>, gctx: &GlobalContext) -> CargoResult<()> {
    let Ok(Some((dir, _))) = configured_store(gctx, ws.root(), true) else {
        return Ok(());
    };
    if !dir.exists() {
        return Ok(());
    }
    gctx.shell().note(format!(
        "units shared with other checkouts were kept in `{}`; build with `CARGO_RUST=0` \
         to compile every unit here, or empty the store with `cargo rust clear`",
        dir.display()
    ))
}

/// The device number of the volume holding `dir`, for the store's
/// registration of build directories; `None` where it is not known.
#[cfg(unix)]
fn volume_of(dir: &Path) -> Option<u64> {
    Stat::of(dir).ok().map(|s| s.dev)
}

#[cfg(not(unix))]
fn volume_of(_dir: &Path) -> Option<u64> {
    None
}

/// Whether two existing directories are on the same volume.
#[cfg(unix)]
fn same_volume(a: &Path, b: &Path) -> bool {
    match (Stat::of(a), Stat::of(b)) {
        (Ok(a), Ok(b)) => a.dev == b.dev,
        _ => false,
    }
}

/// Whether two existing directories are on the same volume: here, under the
/// same drive or share prefix; volumes mounted in folders are not told apart.
#[cfg(not(unix))]
fn same_volume(a: &Path, b: &Path) -> bool {
    let prefix = |p: &Path| {
        p.canonicalize().ok().and_then(|p| {
            p.components()
                .next()
                .map(|c| c.as_os_str().to_ascii_lowercase())
        })
    };
    matches!((prefix(a), prefix(b)), (Some(x), Some(y)) if x == y)
}

/// Every regular file below `dir`.
fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(t) if t.is_file() => out.push(entry.path()),
                _ => {}
            }
        }
    }
    out
}

/// The common `.git` directory of the repository holding `dir`, through the
/// `commondir` of a linked worktree.
fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    let (git_dir, _) = git_dirs(dir)?;
    Some(git_dir)
}

/// The common git directory and the worktree's own git directory.
fn git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    for ancestor in dir.ancestors() {
        let dot_git = ancestor.join(".git");
        let Ok(meta) = fs::metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some((dot_git.clone(), dot_git));
        }
        let text = fs::read_to_string(&dot_git).ok()?;
        let own = ancestor.join(text.strip_prefix("gitdir:")?.trim());
        let common = fs::read_to_string(own.join("commondir"))
            .map(|c| own.join(c.trim()))
            .unwrap_or_else(|_| own.join("../.."));
        return Some((paths::normalize_path(&common), own));
    }
    None
}

/// The commit checked out in the worktree holding `dir`, read from its
/// `HEAD`, loose refs and packed refs.
fn git_head(dir: &Path) -> Option<String> {
    let (common, own) = git_dirs(dir)?;
    let head = fs::read_to_string(own.join("HEAD")).ok()?;
    let head = head.trim();
    let Some(reference) = head.strip_prefix("ref:") else {
        return Some(head.to_owned());
    };
    let reference = reference.trim();
    for git in [&own, &common] {
        if let Ok(id) = fs::read_to_string(git.join(reference)) {
            return Some(id.trim().to_owned());
        }
    }
    let packed = fs::read_to_string(common.join("packed-refs")).ok()?;
    packed.lines().find_map(|line| {
        let (id, name) = line.split_once(' ')?;
        (name == reference).then(|| id.to_owned())
    })
}
