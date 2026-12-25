//! Sharing compiled units between the checkouts of a project.
//!
//! Every checkout keeps its own build directory. Before rustc runs for a
//! unit, [`UnitShare::start`] looks the unit up in a [`Store`] shared by the
//! checkouts and, on a hit, clones the stored outputs into the build
//! directory and replays what rustc printed, instead of running it. On a
//! miss rustc runs as usual and [`Started::finish`] stores the outputs. See
//! the `crateshare-store` crate for the rules that keep this correct.
//!
//! The store is found from the `[crateshare]` table of the configuration
//! (`store = "<dir>"`, relative to the directory holding `.cargo/`), else in
//! the repository's common git directory, `.git/crateshare`, so every
//! worktree of a repository shares one. `CRATESHARE=0` or
//! `crateshare.enabled = false` turns it off.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use crate::util::data_structures::{HashMap, HashSet};
use cargo_util::{ProcessBuilder, paths};
use crateshare_store::{
    CheckoutUse, ContentIndex, Entry, Input, Key, KeyHasher, Kind, Manifest, Origin, Provenance,
    Roots, Snapshot, Stat, Store, UnitLock, UnitRecord, Units, UnitsLock, changed_since,
    git_common_dir, git_dirs, hash_bytes, hash_file_with, now_nanos, read_file,
    resolve_default_store, same_volume, volume_of,
    warm::{Journal, WarmUnit},
};
use filetime::FileTime;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::compiler::build_context::RustcTargetData;
use crate::compiler::build_runner::OutputFile;
use crate::compiler::unit_graph::UnitGraph;
use crate::compiler::{
    BuildConfig, BuildContext, BuildRunner, CompileKind, CompileMode, CrateType, Executor,
    FileFlavor, Unit, fingerprint,
};
use crate::context::{ConfigRelativePath, FeatureUnification};
use crate::resolver::{CliFeatures, HasDevUnits};
use crate::util::interning::InternedString;
use crate::util::{CargoResult, GlobalContext, StableHasher};
use crate::workspace::profiles::{Profile, ProfileRoot, Profiles};
use crate::workspace::{PackageId, Target, Workspace};

mod pe;
mod script;
mod seed;
pub use script::{ScriptPlan, exec_script};

/// Parallel frontend thread setting for `[crateshare]`: `true` picks up to 8
/// threads (`min(cores, 8)`), `false` or `1` disables it, or an explicit count.
#[derive(Deserialize)]
#[serde(untagged)]
enum ParallelFrontend {
    Bool(bool),
    Threads(usize),
}

/// The `[crateshare]` configuration table.
#[derive(Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct Config {
    enabled: Option<bool>,
    store: Option<ConfigRelativePath>,
    /// Profiles never stored nor restored. Release builds that ship
    /// should not depend on the store being right.
    private_profiles: Option<Vec<String>>,
    /// Path packages whose build script runs are shared, once reviewed:
    /// what a build script reads without declaring it is not verified. The
    /// runs of registry and git packages are shared unless listed in
    /// `unshared_build_scripts`.
    build_scripts: Option<Vec<String>>,
    /// Packages whose build script runs are never shared; `"*"` for all.
    unshared_build_scripts: Option<Vec<String>>,
    /// Whether restored units compiled incrementally are compiled again in
    /// the background for their caches (on unless `false`).
    warm_incremental: Option<bool>,
    /// Whether the incremental caches of the units of the workspace are shared
    /// directly in the store, through unstable options, see [`seed`] (off
    /// unless `true` or `fast-dev = true`).
    share_incremental: Option<bool>,
    /// Whether each checkout keeps, besides what it uses, what it used
    /// before its last edit and before its current run of edits, for
    /// undoing edits to restore rather than compile what only it can use:
    /// seconds an undo, for the disk of those builds (off unless `true`).
    keep_for_undo: Option<bool>,
    /// One-stop switch enabling `share-incremental`, `no-embed-metadata`,
    /// `lean-dev` and (on nightly with Cranelift) `cranelift`, unless
    /// individually overridden (on by default; set `fast-dev = false` to keep
    /// stock debuginfo and strictly stable options). Does not turn on
    /// `parallel-frontend` because `-Zthreads` can emit non-deterministic
    /// `.rmeta`/`.rlib` bytes across runs.
    fast_dev: Option<bool>,
    /// Reuse `cargo build` artifacts for third-party (non-path) dependencies
    /// during `cargo check`, `cargo clippy`, `cargo doc`, and `rust-analyzer`
    /// by compiling shareable external dependencies in `Build` mode (on by
    /// default; set `check-reuse-build = false` or
    /// `CRATESHARE_CHECK_REUSE_BUILD=0` to check them as `.rmeta` only).
    check_reuse_build: Option<bool>,
    /// Avoid embedding `.rmeta` inside `.rlib` (`-Zembed-metadata=no`), saving
    /// ~30% disk and I/O; enabled on stable rustc 1.95+ via per-crate
    /// `RUSTC_BOOTSTRAP` with `-Zallow-features=` (off unless `true` or
    /// `fast-dev = true`).
    no_embed_metadata: Option<bool>,
    /// Enable rustc's parallel frontend (`-Zthreads=N`) via per-crate
    /// `RUSTC_BOOTSTRAP` with `-Zallow-features=` on stable rustc (off unless
    /// explicitly set; not enabled by `fast-dev`). Only affects units compiled
    /// while a sharing session is active and does not invalidate fresh units.
    parallel_frontend: Option<ParallelFrontend>,
    /// Reduced debug info in `dev`-root profiles (line tables for workspace
    /// members, none for dependencies; explicit `debug` settings still win).
    lean_dev: Option<bool>,
    /// Use the Cranelift codegen backend for local host crates in `dev`-root
    /// profiles on nightly rustc when `rustc_codegen_cranelift` is installed.
    cranelift: Option<bool>,
    /// Whether builds of tests, examples and benches unify features across
    /// the whole workspace, see [`feature_unification`] (off unless `true`).
    unify_features: Option<bool>,
    /// Whether a build fails when a unit it compiles or restores holds a path
    /// inside its checkout, which no other checkout can use (off unless
    /// `true`; `cargo crateshare why` names the unit and the variable either
    /// way).
    deny_checkout_paths: Option<bool>,
    /// Packages, by name or `name@version`, whose units may hold such a path
    /// when `deny-checkout-paths` is on.
    allowed_checkout_paths: Option<Vec<String>>,
    /// Read by `cargo crateshare gc`; named here so Cargo does not warn about it.
    #[allow(dead_code, reason = "read by the gc tool")]
    max_size: Option<serde::de::IgnoredAny>,
    /// Read by `cargo crateshare gc`, as `max_size`.
    #[allow(dead_code, reason = "read by the gc tool")]
    max_unused: Option<serde::de::IgnoredAny>,
    /// Read by `cargo crateshare gc`, as `max_size`.
    #[allow(dead_code, reason = "read by the gc tool")]
    max_idle: Option<serde::de::IgnoredAny>,
}

impl Config {
    fn fast_dev(&self) -> bool {
        self.fast_dev.unwrap_or(true)
    }

    fn use_check_reuse_build(&self, gctx: &GlobalContext) -> bool {
        if gctx
            .get_env_os("CRATESHARE_CHECK_REUSE_BUILD")
            .is_some_and(|v| v == "0")
        {
            return false;
        }
        self.check_reuse_build.unwrap_or(true)
    }

    fn use_share_incremental(&self) -> bool {
        self.share_incremental.unwrap_or_else(|| self.fast_dev())
    }

    fn use_no_embed_metadata(&self) -> bool {
        self.no_embed_metadata.unwrap_or_else(|| self.fast_dev())
    }

    fn use_lean_dev(&self) -> bool {
        self.lean_dev.unwrap_or_else(|| self.fast_dev())
    }

    fn use_cranelift(&self) -> bool {
        self.cranelift.unwrap_or_else(|| self.fast_dev())
    }

    fn parallel_frontend_threads(&self) -> usize {
        let auto = || thread::available_parallelism().map_or(1, |n| n.get().min(8));
        match &self.parallel_frontend {
            Some(ParallelFrontend::Bool(true)) => auto(),
            Some(ParallelFrontend::Bool(false)) => 1,
            Some(ParallelFrontend::Threads(n)) => *n,
            None => 1,
        }
    }
}

/// Active `[crateshare]` configuration when crateshare is enabled for this
/// Cargo invocation (honors `CRATESHARE=0`, test sandbox isolation, and
/// `crateshare.enabled = false`).
fn active_config(gctx: &GlobalContext) -> Option<Config> {
    let switch = gctx.get_env_os("CRATESHARE");
    if switch.as_ref().is_some_and(|v| *v == "0") {
        return None;
    }
    if gctx.get_env_os("__CARGO_TEST_ROOT").is_some() && switch.is_none_or(|v| v != "1") {
        return None;
    }
    let config = gctx
        .get::<Option<Config>>(["crateshare"])
        .ok()
        .flatten()
        .unwrap_or_default();
    if config.enabled == Some(false) {
        return None;
    }
    Some(config)
}

/// Whether `RUSTC_BOOTSTRAP` is configured either in the process environment
/// or in Cargo's `[env]` configuration table.
fn has_configured_bootstrap(gctx: &GlobalContext) -> bool {
    if gctx.get_env_os("RUSTC_BOOTSTRAP").is_some() {
        return true;
    }
    gctx.env_config()
        .ok()
        .is_some_and(|env| env.contains_key("RUSTC_BOOTSTRAP"))
}

/// Whether crateshare should enable `-Zembed-metadata=no` for `rustc` to avoid
/// duplicating `.rmeta` inside `.rlib`. Further narrowed by
/// [`reconcile_no_embed_metadata`] once profile, extra args, and unit flags are
/// known, keeping artifact planning and rustc invocations in sync.
pub fn wants_no_embed_metadata(
    gctx: &GlobalContext,
    rustc: &crate::util::Rustc,
    rustflags: &[String],
) -> bool {
    let Some(config) = active_config(gctx) else {
        return false;
    };
    if !config.use_no_embed_metadata() {
        return false;
    }
    // 仅拒绝全局 RUSTC_WRAPPER；RUSTC_WORKSPACE_WRAPPER（如 cargo clippy）留待
    // reconcile_no_embed_metadata 按 unit_graph 判定，避免阻断第三方依赖复用 build 缓存
    if rustc.wrapper.is_some()
        || has_configured_bootstrap(gctx)
        || seed::has_any_unstable_or_argfile(rustflags)
    {
        return false;
    }
    // 实测 rustc 1.95+ 稳定版与 nightly 均支持 -Zembed-metadata=no
    rustc.version.major > 1 || (rustc.version.major == 1 && rustc.version.minor >= 95)
}

/// Whether `profiles` selects one of the configured `private-profiles`
/// (default `["dist"]`), which must stay isolated from the shared store and
/// dev-oriented optimizations.
fn is_private_profile(config: &Config, profiles: &Profiles) -> bool {
    let dir_name = profiles.get_dir_name();
    let requested = profiles.requested_profile();
    let base = profiles.base_profile();
    match config.private_profiles.as_deref() {
        Some(list) => list
            .iter()
            .any(|p| p == requested.as_str() || p == dir_name.as_str() || p == base.name.as_str()),
        None => DEFAULT_PRIVATE_PROFILES.iter().any(|p| {
            *p == requested.as_str() || *p == dir_name.as_str() || *p == base.name.as_str()
        }),
    }
}

/// How a build unifies features. With `crateshare.unify-features`, one with
/// dev units (tests, examples, benches) does so across the whole workspace:
/// otherwise `-p a` and `-p b` may each enable other features of a dependency
/// both have, and an edit below them is compiled once for each selection.
///
/// Builds without dev units, such as `--bins`, and those of private profiles
/// keep the features of what they select: what ships gets no feature from a
/// package beside it. So do builds given feature flags, which would otherwise
/// apply to every member having a feature of that name.
pub fn feature_unification(
    ws: &Workspace<'_>,
    requested_profile: InternedString,
    cli_features: &CliFeatures,
    has_dev_units: HasDevUnits,
) -> FeatureUnification {
    let configured = ws.resolve_feature_unification();
    if !matches!(configured, FeatureUnification::Selected) || has_dev_units == HasDevUnits::No {
        return configured;
    }
    // --workspace 选中全部成员，本来就按全工作区统一；带功能开关时保持原样，两者结果一致
    if !cli_features.features.is_empty()
        || cli_features.all_features
        || !cli_features.uses_default_features
    {
        return configured;
    }
    let Some(config) = active_config(ws.gctx()).filter(|c| c.unify_features == Some(true)) else {
        return configured;
    };
    // 档位名写错时这里不报，随后建 Profiles 的地方会报
    match Profiles::new(ws, requested_profile) {
        Ok(profiles) if !is_private_profile(&config, &profiles) => FeatureUnification::Workspace,
        _ => configured,
    }
}

/// Whether `target` produces only Rust library artifacts (`lib` / `rlib`) that
/// rustc archives internally without invoking an external target linker.
pub fn is_rlib_only(target: &Target) -> bool {
    let types = target.rustc_crate_types();
    !types.is_empty()
        && types
            .iter()
            .all(|ct| matches!(ct, CrateType::Lib | CrateType::Rlib))
}

/// Stable signature identifying a third-party `Build` unit across `cargo build`
/// and `cargo check` / `clippy` / `doc`, so check reuse only upgrades units
/// that already have a confirmed `Build` entry in the store.
pub fn external_build_sig(
    pkg_id: PackageId,
    target: &Target,
    profile: &Profile,
    kind: CompileKind,
    features: &[InternedString],
    rustflags: &[String],
    rustc_version: &str,
) -> Key {
    let mut ph = StableHasher::new();
    profile.hash(&mut ph);
    kind.fingerprint_hash().hash(&mut ph);
    let profile_kind_hash = Hasher::finish(&ph);

    let mut h = KeyHasher::new("crateshare built-dep");
    h.str(pkg_id.name().as_str());
    h.str(&pkg_id.version().to_string());
    h.str(&pkg_id.source_id().as_url().to_string());
    h.str(target.name());
    h.str(&profile_kind_hash.to_string());
    h.str(&features.len().to_string());
    for f in features {
        h.str(f.as_str());
    }
    h.str(&rustflags.len().to_string());
    for f in rustflags {
        h.str(f);
    }
    h.str(rustc_version);
    h.finish()
}

/// Returns whether every consumer of `unit` in this build graph only needs
/// its `.rmeta` metadata (e.g. `cargo check` / `clippy` / `doc`), so a
/// promoted external `rlib` `Build` unit can safely downgrade back to
/// `--emit=dep-info,metadata` if full-key restore misses at execution time.
fn only_rmeta_needed_in_graph(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    if build_runner.bcx.roots.contains(unit) {
        return false;
    }
    let graph = &build_runner.bcx.unit_graph;
    let mut visited = HashSet::default();
    let mut queue = VecDeque::new();
    visited.insert(unit.clone());
    queue.push_back(unit.clone());
    let mut has_consumer = false;
    while let Some(curr) = queue.pop_front() {
        for (parent, deps) in graph {
            if !deps.iter().any(|d| d.unit == curr) {
                continue;
            }
            has_consumer = true;
            if !build_runner.only_requires_rmeta(parent, &curr) {
                return false;
            }
            if parent.mode.is_check() || parent.mode.is_doc() || parent.mode.is_doc_scrape() {
                // Check/Doc/Docscrape 消费者只读 `.rmeta`，不再向上传递链接需求
                continue;
            }
            if build_runner.bcx.roots.contains(parent) {
                // 显式作为根单元的 Build（例如 `cargo build` 编 library）不能降级依赖
                return false;
            }
            if visited.insert(parent.clone()) {
                queue.push_back(parent.clone());
            }
        }
    }
    has_consumer
}

/// Whether `unit` is a third-party `rlib`-only `Build` unit that this graph
/// consumes only for its `.rmeta`: a promoted `cargo check` / `clippy` / `doc`
/// dependency. Executing it may downgrade it to a metadata-only check
/// ([`check_fallback_plan`]), which leaves it without its `.rlib`.
pub(crate) fn downgradable_to_check(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    !unit.pkg.package_id().source_id().is_path()
        && !unit.is_std
        && matches!(unit.mode, CompileMode::Build)
        && is_rlib_only(&unit.target)
        && only_rmeta_needed_in_graph(build_runner, unit)
}

/// Downgrades a `Build` invocation of a promoted external `rlib` dependency
/// back to metadata-only `Check` (`--emit=dep-info,metadata`) when its store
/// entry misses or fails verification at execution time.
fn degrade_rustc_to_check(
    rustc: &mut ProcessBuilder,
    own_no_embed_metadata: bool,
    nightly: bool,
    user_bootstrap: bool,
) {
    let old: Vec<std::ffi::OsString> = rustc.get_args().cloned().collect();
    let mut args = Vec::with_capacity(old.len());
    let mut it = old.into_iter().peekable();
    let mut has_other_z = false;
    while let Some(arg) = it.next() {
        if let Some(s) = arg.to_str() {
            if let Some(emits) = s.strip_prefix("--emit=") {
                let kept: Vec<&str> = emits.split(',').filter(|e| *e != "link").collect();
                let mut value = std::ffi::OsString::from("--emit=");
                if kept.is_empty() {
                    value.push("dep-info,metadata");
                } else {
                    value.push(kept.join(","));
                }
                args.push(value);
                continue;
            }
            if s == "--emit" {
                args.push(arg);
                if let Some(next) = it.next() {
                    if let Some(emits) = next.to_str() {
                        let kept: Vec<&str> = emits.split(',').filter(|e| *e != "link").collect();
                        if kept.is_empty() {
                            args.push("dep-info,metadata".into());
                        } else {
                            args.push(kept.join(",").into());
                        }
                    } else {
                        args.push(next);
                    }
                }
                continue;
            }
            if s == "-Zembed-metadata=no" {
                continue;
            }
            if s == "-Z" && it.peek().and_then(|v| v.to_str()) == Some("embed-metadata=no") {
                let _ = it.next();
                continue;
            }
            if s.starts_with("-Z")
                && s != "-Zallow-features="
                && !(s == "-Z" && it.peek().and_then(|v| v.to_str()) == Some("allow-features="))
            {
                has_other_z = true;
            }
        }
        args.push(arg);
    }
    if own_no_embed_metadata && !nightly && !user_bootstrap && !has_other_z {
        // 撤掉仅为 -Zembed-metadata=no 注入的空特性名单与单 crate RUSTC_BOOTSTRAP
        let mut cleaned = Vec::with_capacity(args.len());
        let mut it = args.into_iter().peekable();
        while let Some(arg) = it.next() {
            if let Some(s) = arg.to_str() {
                if s == "-Zallow-features=" {
                    continue;
                }
                if s == "-Z" && it.peek().and_then(|v| v.to_str()) == Some("allow-features=") {
                    let _ = it.next();
                    continue;
                }
            }
            cleaned.push(arg);
        }
        args = cleaned;
        rustc.env_remove("RUSTC_BOOTSTRAP");
    }
    rustc.args_replace(&args);
}

/// Independent execution-time downgrade plan for a promoted external `rlib`
/// `Build` unit whose graph consumers only need `.rmeta`. Runs even when the
/// sharing [`Session`] is unavailable or skipped (e.g. `force_rebuild`, store
/// errors, or unkeyable inputs), ensuring cold checks never turn into cold
/// builds or archive missing native static libraries.
pub struct CheckFallbackPlan {
    non_check_outputs: Vec<PathBuf>,
    own_no_embed_metadata: bool,
    nightly: bool,
    user_bootstrap: bool,
}

impl CheckFallbackPlan {
    /// Removes stale or partially restored non-metadata outputs (such as
    /// `.rlib`) and rewrites `rustc` to `--emit=dep-info,metadata`.
    pub fn apply(&self, rustc: &mut ProcessBuilder) {
        for path in &self.non_check_outputs {
            let _ = fs::remove_file(path);
        }
        degrade_rustc_to_check(
            rustc,
            self.own_no_embed_metadata,
            self.nightly,
            self.user_bootstrap,
        );
    }
}

/// Builds a [`CheckFallbackPlan`] directly from `build_runner` without
/// depending on [`Session::get`], returning `Some` whenever `unit` is a
/// third-party `rlib`-only `Build` unit consumed exclusively for `.rmeta`.
pub fn check_fallback_plan(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    outputs: &[OutputFile],
    rustc_dep_info: &Path,
) -> Option<CheckFallbackPlan> {
    if !downgradable_to_check(build_runner, unit) {
        return None;
    }
    let non_check_outputs = outputs
        .iter()
        .map(|o| o.path.clone())
        .filter(|p| p.extension() != Some(OsStr::new("rmeta")) && p != rustc_dep_info)
        .collect();
    let own_no_embed_metadata = build_runner
        .bcx
        .target_data
        .info(unit.kind)
        .crateshare_no_embed_metadata()
        && unit.benefits_from_no_embed_metadata();
    let nightly = matches!(
        build_runner.bcx.rustc().version.pre.as_str(),
        "dev" | "nightly"
    );
    let user_bootstrap = has_configured_bootstrap(build_runner.bcx.gctx);
    Some(CheckFallbackPlan {
        non_check_outputs,
        own_no_embed_metadata,
        nightly,
        user_bootstrap,
    })
}

/// Opens the existing store (read-only discovery; never creates directories)
/// when `cargo check` / `clippy` / `doc` may reuse already-built external
/// dependencies from `cargo build`. Disabled whenever sharing itself is
/// bypassed (e.g. `cargo fix` / `force_rebuild` / `primary_unit_rustc`).
pub fn open_check_reuse_store(
    ws: &Workspace<'_>,
    profiles: &Profiles,
    build_config: &BuildConfig,
) -> Option<Store> {
    if build_config.force_rebuild || build_config.primary_unit_rustc.is_some() {
        return None;
    }
    let gctx = ws.gctx();
    if !gctx.cli_unstable().build_dir_new_layout || gctx.cli_unstable().fine_grain_locking {
        return None;
    }
    let build = ws.build_dir().into_path_unlocked();
    let Ok(Some((store_dir, config))) = configured_store(gctx, ws.root(), &build, true) else {
        return None;
    };
    if !config.use_check_reuse_build(gctx) || is_private_profile(&config, profiles) {
        return None;
    }
    if !same_volume(&store_dir, &build) {
        return None;
    }
    Store::open_existing(&store_dir).ok().flatten()
}

/// Finalizes crateshare's automatic `-Zembed-metadata=no` before artifact
/// outputs, `--extern` args, fingerprints, or `rustc` commands are computed.
/// Disables it on private profiles (e.g. `dist`), on non-dev profiles when
/// enabled only implicitly via `fast-dev`, or whenever any unit carries user
/// `-Z`/`@argfile` flags or manifest `RUSTC_BOOTSTRAP`.
pub fn reconcile_no_embed_metadata(
    ws: &Workspace<'_>,
    profiles: &Profiles,
    extra_compiler_args: &HashMap<Unit, Vec<String>>,
    unit_graph: &UnitGraph,
    target_data: &mut RustcTargetData<'_>,
) {
    let gctx = ws.gctx();
    let Some(config) = active_config(gctx) else {
        target_data.disable_crateshare_no_embed_metadata();
        return;
    };
    let is_private = is_private_profile(&config, profiles);
    let base = profiles.base_profile();
    // 仅由 fast-dev 隐式开启时，只作用于 dev/test 根档位；dist 等私有档位一律保持原版行为
    let implicit_non_dev = config.no_embed_metadata.is_none() && base.root != ProfileRoot::Debug;
    // 若 RUSTC_WORKSPACE_WRAPPER 会实际包装到需要 -Zembed-metadata=no 的工作区成员（例如
    // 自定义 wrapper 跑 cargo build），则整轮回退；而 cargo clippy 下工作区成员皆为 Check
    // 模式，不受影响，第三方依赖仍与 cargo build 共享同一份缓存
    let workspace_wrapper_hits_no_embed = target_data.rustc.workspace_wrapper.is_some()
        && unit_graph
            .keys()
            .any(|u| ws.is_member(&u.pkg) && u.benefits_from_no_embed_metadata());
    let has_user_unstable = extra_compiler_args
        .values()
        .any(|args| seed::has_any_unstable_or_argfile(args))
        || unit_graph.keys().any(|u| {
            seed::has_any_unstable_or_argfile(&u.rustflags)
                || seed::has_any_unstable_or_argfile(&u.profile.rustflags)
                || u.pkg
                    .manifest()
                    .metadata()
                    .env_vars()
                    .any(|(k, _)| k == "RUSTC_BOOTSTRAP")
        });
    if is_private
        || implicit_non_dev
        || workspace_wrapper_hits_no_embed
        || has_user_unstable
        || has_configured_bootstrap(gctx)
    {
        target_data.disable_crateshare_no_embed_metadata();
    }
}

/// Whether `flags` request LTO, bitcode embedding, or coverage instrumentation
/// incompatible with the Cranelift backend (accepting both hyphen and
/// underscore forms that `rustc -C` accepts, e.g. `instrument_coverage`).
pub(crate) fn flags_incompatible_with_cranelift<S: AsRef<str>>(flags: &[S]) -> bool {
    let mut i = 0;
    while i < flags.len() {
        let a = flags[i].as_ref();
        let codegen = match a {
            "-C" | "--codegen" => {
                i += 1;
                flags.get(i).map(AsRef::as_ref)
            }
            _ => a
                .strip_prefix("--codegen=")
                .or_else(|| a.strip_prefix("-C"))
                .or_else(|| {
                    // 识别合并短选项（如 `-gCinstrument-coverage` 或 `-gC` 后跟参数），
                    // 遇到带参数的短选项（如 `-L` / `-o`）立即停止，避免把路径误判为 `-C`
                    let rest = a.strip_prefix('-')?;
                    if rest.starts_with('-') {
                        return None;
                    }
                    let mut chars = rest.char_indices();
                    while let Some((idx, ch)) = chars.next() {
                        match ch {
                            'C' => {
                                let tail = &rest[idx + 1..];
                                return if tail.is_empty() {
                                    i += 1;
                                    flags.get(i).map(AsRef::as_ref)
                                } else {
                                    Some(tail)
                                };
                            }
                            // rustc 无参短选项：可以继续向后扫描紧接的短选项
                            'g' | 'O' | 'v' | 'V' | 'h' => continue,
                            // 其余带参数短选项（如 -L/-l/-o/-Z/-A/-W/-D/-F）吃掉剩余字符
                            _ => return None,
                        }
                    }
                    None
                }),
        };
        if let Some(c) = codegen {
            let norm = c.replace('_', "-");
            if norm == "instrument-coverage"
                || norm.starts_with("instrument-coverage=")
                || norm == "linker-plugin-lto"
                || norm.starts_with("linker-plugin-lto=")
                || (norm.starts_with("embed-bitcode")
                    && !matches!(norm.as_str(), "embed-bitcode=no" | "embed-bitcode=false"))
                || (norm == "lto"
                    || (norm.starts_with("lto=")
                        && !matches!(norm.as_str(), "lto=off" | "lto=false" | "lto=no")))
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Checks global/host rustflags from env or Cargo config for options
/// incompatible with Cranelift (LTO, bitcode, coverage).
fn env_flags_incompatible_with_cranelift(gctx: &GlobalContext, host: &str) -> bool {
    let mut flags = Vec::new();
    if let Some(encoded) = gctx.get_env_os("CARGO_ENCODED_RUSTFLAGS") {
        if let Some(s) = encoded.to_str() {
            flags.extend(s.split('\x1f').filter(|f| !f.is_empty()).map(str::to_owned));
        }
    } else if let Some(raw) = gctx.get_env_os("RUSTFLAGS") {
        if let Some(s) = raw.to_str() {
            flags.extend(s.split_whitespace().map(str::to_owned));
        }
    }
    if let Ok(Some(cfg_flags)) =
        gctx.get::<Option<crate::context::StringList>>(["build", "rustflags"])
    {
        flags.extend(cfg_flags.as_slice().iter().cloned());
    }
    if let Ok(target_cfg) = gctx.target_cfg_triple(host) {
        if let Some(tf) = target_cfg.rustflags {
            flags.extend(tf.val.as_slice().iter().cloned());
        }
    }
    flags_incompatible_with_cranelift(&flags)
}

/// Disables crateshare's automatic Cranelift backend when resolved target
/// rustflags (including `[target.'cfg(...)']` tables) or `cargo rustc` extra
/// arguments request LTO, bitcode, or coverage incompatible with Cranelift.
pub fn reconcile_cranelift(
    target_data: &RustcTargetData<'_>,
    extra_rustc_args: Option<&[String]>,
    profiles: &mut Profiles,
) {
    let conflict = target_data
        .all_rustflags()
        .any(flags_incompatible_with_cranelift)
        || extra_rustc_args.is_some_and(flags_incompatible_with_cranelift);
    if conflict {
        profiles.disable_default_dev_codegen_backend();
    }
}

/// Profile-level optimizations configured under `[crateshare]`.
pub struct ProfileOpts {
    /// Use `line-tables-only` for workspace members and `debug = false` for
    /// dependencies in `dev`-root profiles unless explicitly overridden.
    pub lean_dev: bool,
    /// Use Cranelift for local host crates in `dev`-root profiles on nightly
    /// when `rustc_codegen_cranelift` is present in sysroot.
    pub cranelift: bool,
}

/// Returns profile-level options from `[crateshare]` for `rustc`.
pub fn profile_opts(gctx: &GlobalContext, rustc: &crate::util::Rustc) -> ProfileOpts {
    let Some(config) = active_config(gctx) else {
        return ProfileOpts {
            lean_dev: false,
            cranelift: false,
        };
    };
    let lean_dev = config.use_lean_dev();
    let cranelift = config.use_cranelift()
        && matches!(rustc.version.pre.as_str(), "nightly" | "dev")
        && !env_flags_incompatible_with_cranelift(gctx, &rustc.host)
        && has_cranelift_backend(rustc);
    ProfileOpts {
        lean_dev,
        cranelift,
    }
}

/// Checks whether the `rustc_codegen_cranelift` backend component is installed
/// in `rustc`'s sysroot.
fn has_cranelift_backend(rustc: &crate::util::Rustc) -> bool {
    let mut cmd = rustc.process_no_wrapper();
    cmd.arg("--print").arg("sysroot");
    let Ok((sysroot, _)) = rustc.cached_output(&cmd, 0) else {
        return false;
    };
    let backends = Path::new(sysroot.trim())
        .join("lib/rustlib")
        .join(rustc.host.as_str())
        .join("codegen-backends");
    fs::read_dir(&backends).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.contains("rustc_codegen_cranelift"))
        })
    })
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

/// Makes rustc print its log. A unit compiled with it is left out of the
/// store, and of the incremental caches checkouts share: the log is printed
/// only when rustc runs, and the compile after one that wrote an
/// incremental cache with it set panics once as it ends (`trimmed_def_paths`
/// called, no diagnostic emitted), which would then happen in another
/// checkout.
const RUSTC_LOG: &str = "RUSTC_LOG";

/// Set by Cargo for rustc but different on every run (jobserver handles).
const VOLATILE_ENV: &[&str] = &["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];

/// Set by Cargo for rustc and naming where Cargo itself is, which differs
/// between installations of the same Cargo. Left out of the key of a unit
/// Cargo runs rustc itself for, which has the version of Cargo instead: a
/// crate that reads it with `env!` has it among the variables rustc
/// reports, which a restore checks. A wrapper may read it: kept then.
fn locates_cargo(name: &str, through_wrapper: bool) -> bool {
    name == crate::CARGO_ENV && !through_wrapper
}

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
    /// The roots of path packages of this build inside [`Session::immutable`]
    /// directories, whose files may change.
    mutable: Vec<PathBuf>,
    /// The directories of the units of this build that hold no Rust
    /// `dylib`, whose dynamic libraries (`cdylib`s) rustc never links.
    no_rust_dylib: BTreeSet<PathBuf>,
    private_profiles: Vec<String>,
    build_scripts: Vec<String>,
    unshared_build_scripts: Vec<String>,
    deny_checkout_paths: bool,
    allowed_checkout_paths: Vec<String>,
    /// The inherited variables build script runs are keyed by, see
    /// [`script::tool_env`].
    tool_env: Vec<(String, String)>,
    /// What `PATH` finds, see [`script::path_programs`].
    path_programs: std::sync::OnceLock<String>,
    /// What the C compilers of each target say they are, see `script`.
    toolchains: Mutex<BTreeMap<String, Option<String>>>,
    index: RwLock<ContentIndex>,
    index_path: PathBuf,
    report_path: PathBuf,
    provenance: Provenance,
    report: Mutex<Report>,
    /// Where each unit of the build directory came from, see
    /// [`crateshare_store::UnitRecord`].
    units: Mutex<Units>,
    units_path: PathBuf,
    /// This build's log of restored units, see [`Session::record`].
    log_path: PathBuf,
    /// Lazily started background workers for hashing and publishing compiled
    /// units off Cargo's critical path.
    bg: Mutex<BgState>,
    /// The `crateshare` tool, run once a day to clean the store, and after
    /// builds that restored units to warm their incremental caches.
    gc_tool: Option<PathBuf>,
    /// Where restored units to warm are listed, when they are warmed, see
    /// [`crateshare_store::warm`].
    warm_dir: Option<PathBuf>,
    /// Starting incremental caches from other checkouts', when on and
    /// rustc allows it.
    seed: Option<seed::Seed>,
    /// `crateshare.keep-for-undo`.
    keep_for_undo: bool,
    /// Threads for rustc's parallel frontend (`-Zthreads=N`, `<= 1` disables).
    parallel_frontend: usize,
    /// Whether rustc is nightly/dev.
    nightly: bool,
    /// Whether the user set `RUSTC_BOOTSTRAP` in the environment.
    user_bootstrap: bool,
    /// Whether this build listed units to warm.
    warm_listed: std::sync::atomic::AtomicBool,
    /// The bytes this build stored, see [`Session::start_gc`].
    stored_bytes: portable_atomic::AtomicU64,
    /// The variables that pick the toolchain, for the rustc run later.
    rustup_env: Vec<(String, Option<String>)>,
    /// The rustc of this build: units run through a wrapper are not warmed.
    rustc_path: PathBuf,
}

/// What happened to the units of a build, written to
/// `<build-dir>/crateshare/last-build.json`.
#[derive(Default, Serialize)]
struct Report {
    restored: u32,
    published: u32,
    /// Why units compiled here were not stored.
    not_published: BTreeMap<&'static str, u32>,
    /// When the build ended, in seconds since the epoch.
    finished_at: u64,
    /// The units compiled, and build scripts run, here rather than
    /// restored, and why; see `cargo crateshare why`.
    compiled: Vec<Compiled>,
    /// The units this build compiled or restored whose outputs hold a path
    /// inside the checkout, so that no other checkout can restore them, and
    /// what holds it; see `cargo crateshare why`.
    bound: Vec<Compiled>,
}

#[derive(Serialize)]
struct Compiled {
    unit: String,
    why: String,
    /// The package of the unit, as `name` and `name@version`, which
    /// `crateshare.allowed-checkout-paths` lists.
    #[serde(skip)]
    package: Option<(String, String)>,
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
const SKETCH: &str = "crateshare-key.json";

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

/// What a unit holds a path of its checkout through, as [`Manifest::bound_by`]
/// words it: `found` are the indexes of the paths a scan of its outputs found,
/// and `vars` the variables each of the paths is the value of.
fn held_in_outputs(found: &[usize], vars: &[Vec<String>]) -> String {
    let mut names: Vec<String> = found
        .iter()
        .flat_map(|&i| vars[i].iter().cloned())
        .collect();
    names.sort();
    names.dedup();
    match names.len() {
        0 => "a directory of the checkout outside the workspace".to_owned(),
        1 => format!("the value of {}", listed(&names)),
        _ => format!("the values of {}", listed(&names)),
    }
}

/// What entries stored before [`Manifest::bound_by`] was recorded say.
const BOUND_BY_UNKNOWN: &str = "a path inside the checkout";

/// How a unit is named in `cargo crateshare why`.
fn label(unit: &Unit) -> String {
    format!(
        "{} {} ({})",
        unit.pkg.name(),
        unit.pkg.version(),
        unit.target.description_named()
    )
}

type BgJob = Box<dyn FnOnce() + Send + 'static>;

/// Small worker pool that hashes and publishes compiled units asynchronously
/// so downstream crates can start compiling as soon as `rustc` finishes.
struct BackgroundPool {
    tx: Option<mpsc::Sender<BgJob>>,
    workers: Vec<JoinHandle<()>>,
}

impl BackgroundPool {
    fn new() -> BackgroundPool {
        let (tx, rx) = mpsc::channel::<BgJob>();
        let rx = Arc::new(Mutex::new(rx));
        // 留出大部分核给 rustc，后台入库只吃少量核并配合 blake3 并行分块
        let count = thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(2, 4));
        let mut workers = Vec::with_capacity(count);
        for i in 0..count {
            let rx = Arc::clone(&rx);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("crateshare-pub-{i}"))
                .spawn(move || {
                    loop {
                        let job = rx.lock().unwrap().recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    }
                })
            {
                workers.push(handle);
            }
        }
        BackgroundPool {
            tx: Some(tx),
            workers,
        }
    }

    fn submit(&self, job: BgJob) -> Result<(), BgJob> {
        match &self.tx {
            Some(tx) => tx.send(job).map_err(|e| e.0),
            None => Err(job),
        }
    }

    fn join(mut self) {
        self.tx.take();
        let me = thread::current().id();
        for worker in self.workers.drain(..) {
            if worker.thread().id() != me {
                let _ = worker.join();
            }
        }
    }
}

enum BgState {
    Uninit,
    Running(BackgroundPool),
    Closed,
}

/// Per-[`BuildRunner`] slot holding the sharing [`Session`] for that build so
/// concurrent `BuildRunner`s in the same process never share or steal each
/// other's session.
#[derive(Clone)]
pub(crate) struct SessionSlot {
    inner: Arc<Mutex<Option<Option<Arc<Session>>>>>,
}

impl SessionSlot {
    pub(crate) fn new() -> SessionSlot {
        SessionSlot {
            inner: Arc::new(Mutex::new(None)),
        }
    }
}

/// Keeps the active [`Session`] of a build alive until all units finish,
/// drains its background publishing workers on the main thread, and drops the
/// session deterministically before `BuildRunner::compile` returns.
/// Fresh builds that never open a session do no work here.
pub struct BuildGuard {
    slot: SessionSlot,
}

impl BuildGuard {
    pub fn new(build_runner: &BuildRunner<'_, '_>) -> BuildGuard {
        BuildGuard {
            slot: build_runner.rust_share_session.clone(),
        }
    }
}

impl Drop for BuildGuard {
    fn drop(&mut self) {
        let session = self.slot.inner.lock().unwrap().take().flatten();
        if let Some(session) = session {
            session.flush_bg();
            drop(session);
        }
    }
}

/// Says so when a unit this build compiled or restored holds a path inside its
/// checkout, which no other checkout can restore: a warning by default, an error
/// with `crateshare.deny-checkout-paths`. Packages in
/// `crateshare.allowed-checkout-paths` are left out.
pub fn check_checkout_paths(build_runner: &BuildRunner<'_, '_>) -> CargoResult<()> {
    let session = build_runner
        .rust_share_session
        .inner
        .lock()
        .unwrap()
        .clone()
        .flatten();
    let Some(session) = session else {
        return Ok(());
    };
    // 入库在后台做，带不带路径要等它们做完才知道
    session.flush_bg();
    let report = session.report.lock().unwrap();
    let mut bound: Vec<&Compiled> = report
        .bound
        .iter()
        .filter(|b| {
            !b.package.as_ref().is_some_and(|(name, versioned)| {
                session
                    .allowed_checkout_paths
                    .iter()
                    .any(|a| a == name || a == versioned)
            })
        })
        .collect();
    if bound.is_empty() {
        return Ok(());
    }
    bound.sort_by(|a, b| a.unit.cmp(&b.unit));
    let count = match bound.len() {
        1 => "1 unit".to_owned(),
        n => format!("{n} units"),
    };
    if !session.deny_checkout_paths {
        let names: Vec<&str> = bound.iter().take(3).map(|b| b.unit.as_str()).collect();
        let more = bound.len().saturating_sub(names.len());
        build_runner.bcx.gctx.shell().warn(format!(
            "crateshare: the output of {count} names a path inside this checkout, so no other \
             checkout can reuse it ({}{}); `cargo crateshare why` shows which variable, \
             `crateshare.deny-checkout-paths = true` makes this an error",
            names.join(", "),
            if more > 0 {
                format!(", and {more} more")
            } else {
                String::new()
            }
        ))?;
        return Ok(());
    }
    let mut msg = format!(
        "crateshare: the output of {count} names a path inside its checkout, \
         so no other checkout can use it:"
    );
    for b in bound.iter().take(SHOWN_BOUND) {
        msg.push_str(&format!("\n  {}: {}", b.unit, b.why));
    }
    if bound.len() > SHOWN_BOUND {
        msg.push_str(&format!("\n  ... and {} more", bound.len() - SHOWN_BOUND));
    }
    msg.push_str(
        "\nhelp: read the path while the program runs instead of embedding it when compiling, \
         or list the package in `crateshare.allowed-checkout-paths`; \
         `crateshare.deny-checkout-paths = false` turns this check off",
    );
    anyhow::bail!(msg)
}

/// How many units [`check_checkout_paths`] lists before summing up the rest.
const SHOWN_BOUND: usize = 20;

impl Session {
    fn get(build_runner: &BuildRunner<'_, '_>) -> CargoResult<Option<Arc<Session>>> {
        let config = &build_runner.bcx.build_config;
        // `cargo fix` 与强制重编：只关这一次构建，不记进下面的缓存
        if config.force_rebuild || config.primary_unit_rustc.is_some() {
            return Ok(None);
        }
        let mut slot = build_runner.rust_share_session.inner.lock().unwrap();
        if let Some(cached) = &*slot {
            return Ok(cached.as_ref().map(Arc::clone));
        }
        let build = build_runner.bcx.ws.build_dir().into_path_unlocked();
        // 共享出了问题只关共享，构建照常进行
        let session = match Session::new(build_runner, &build) {
            Ok(session) => session.map(Arc::new),
            Err(e) => {
                let msg = format!("crateshare: not sharing build units: {e:#}");
                build_runner.bcx.gctx.shell().warn(msg)?;
                None
            }
        };
        *slot = Some(session.as_ref().map(Arc::clone));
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
        let Some((store_dir, config)) = configured_store(gctx, ws.root(), build, true)? else {
            return Ok(None);
        };

        let Some(checkout) = checkout_root(bcx) else {
            return Ok(None);
        };

        paths::create_dir_all(build)?;
        paths::create_dir_all(&store_dir)?;
        // 只在同一卷上共享：克隆才零拷贝，也不把产物写到别的盘上
        let same_volume = same_volume(&store_dir, build);
        if !same_volume {
            gctx.shell().warn(format!(
                "crateshare: not sharing build units: the store `{}` is on another volume than \
                 the build directory `{}`",
                store_dir.display(),
                build.display()
            ))?;
            return Ok(None);
        }
        let store = match Store::open(&store_dir) {
            Ok(s) => s,
            Err(e) => {
                debug!("crateshare: cannot open store {}: {e}", store_dir.display());
                return Ok(None);
            }
        };
        let Some(roots) = Roots::new(&checkout, build).and_then(|r| r.with_store(store.root()))
        else {
            return Ok(None);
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
        let parallel_frontend = config.parallel_frontend_threads();
        let use_share_incremental = config.use_share_incremental();
        let mut private_profiles = config.private_profiles.unwrap_or_else(|| {
            DEFAULT_PRIVATE_PROFILES
                .iter()
                .map(|s| s.to_string())
                .collect()
        });
        private_profiles.sort();
        let private_dir = build.join("crateshare");
        paths::create_dir_all(&private_dir)?;
        let gc_tool = Some(
            home.join("bin")
                .join(format!("cargo-crateshare{}", std::env::consts::EXE_SUFFIX)),
        )
        .filter(|p| p.is_file());
        // warm 被强杀时它起的 rustc 也要停下或继续拿着构建锁，做不到的平台由 warm 自己放弃
        let warm_dir = (config.warm_incremental != Some(false) && gc_tool.is_some())
            .then(|| private_dir.join("warm"));
        let nightly = bcx.rustc().version.pre.starts_with("nightly")
            || bcx.rustc().version.pre.starts_with("dev");
        let user_bootstrap = has_configured_bootstrap(gctx);
        let seed = use_share_incremental
            .then(|| {
                seed::Seed::new(
                    &store,
                    ws.root(),
                    &checkout,
                    &outside_workspace(bcx, &checkout),
                    build,
                    &bcx.rustc().path,
                    &bcx.rustc().verbose_version,
                    nightly,
                    user_bootstrap,
                )
            })
            .flatten();
        let rustup_env = ["RUSTUP_TOOLCHAIN", "RUSTUP_HOME"]
            .into_iter()
            .map(|name| {
                let value = gctx
                    .get_env_os(name)
                    .and_then(|v| v.to_str().map(str::to_owned));
                (name.to_owned(), value)
            })
            .collect();
        let immutable = vec![
            home.join("registry").join("src"),
            home.join("git").join("checkouts"),
        ];
        // 路径依赖也可以指到注册表的解包目录里：那里的文件照样会改
        let mut mutable: Vec<PathBuf> = bcx
            .unit_graph
            .keys()
            .filter(|u| u.pkg.package_id().source_id().is_path())
            .map(|u| u.pkg.root().to_path_buf())
            .filter(|root| immutable.iter().any(|d| root.starts_with(d)))
            .collect();
        mutable.sort();
        mutable.dedup();
        let is_dylib = |u: &Unit| u.target.rustc_crate_types().contains(&CrateType::Dylib);
        let dylib_dirs: BTreeSet<PathBuf> = bcx
            .unit_graph
            .keys()
            .filter(|u| is_dylib(u))
            .map(|u| build_runner.files().deps_dir(u))
            .collect();
        let no_rust_dylib = bcx
            .unit_graph
            .keys()
            .map(|u| build_runner.files().deps_dir(u))
            .filter(|dir| !dylib_dirs.contains(dir))
            .collect();
        static NEXT_SESSION: portable_atomic::AtomicU64 = portable_atomic::AtomicU64::new(0);
        let log_seq = NEXT_SESSION.fetch_add(1, portable_atomic::Ordering::Relaxed);
        Ok(Some(Session {
            store,
            remap,
            rustc_version: bcx.rustc().verbose_version.clone(),
            immutable,
            mutable,
            no_rust_dylib,
            private_profiles,
            build_scripts: config.build_scripts.unwrap_or_default(),
            unshared_build_scripts: config.unshared_build_scripts.unwrap_or_default(),
            deny_checkout_paths: config.deny_checkout_paths.unwrap_or(false),
            allowed_checkout_paths: config.allowed_checkout_paths.unwrap_or_default(),
            tool_env: script::tool_env(gctx.env()),
            path_programs: std::sync::OnceLock::new(),
            toolchains: Mutex::new(BTreeMap::new()),
            index: RwLock::new(ContentIndex::load(&private_dir.join("index.json"))),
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
            log_path: private_dir.join(format!("units-{}-{log_seq}.log", std::process::id())),
            bg: Mutex::new(BgState::Uninit),
            gc_tool,
            warm_dir,
            seed,
            keep_for_undo: config.keep_for_undo == Some(true),
            parallel_frontend,
            nightly,
            user_bootstrap,
            warm_listed: std::sync::atomic::AtomicBool::new(false),
            stored_bytes: portable_atomic::AtomicU64::new(0),
            rustup_env,
            rustc_path: bcx.rustc().path.clone(),
            roots,
        }))
    }

    /// What `path`, the inherited `PATH`, finds, see
    /// [`script::path_programs`].
    fn path_programs(&self, path: &str) -> &str {
        self.path_programs
            .get_or_init(|| script::path_programs(path))
    }

    /// The content hash and stat of a regular file, from the index when it
    /// did not change.
    fn hash(&self, path: &Path) -> Option<(Key, Stat)> {
        let stat = Stat::of(path).ok()?;
        if stat.kind != Kind::File {
            return None;
        }
        if let Some(key) = self.index.read().unwrap().cached(path, &stat) {
            return Some((key, stat));
        }
        // 读文件时不占着索引的锁：别的单元同时也在算哈希
        let _span = tracing::info_span!("hash_read", path = %path.display()).entered();
        let (key, hashed_at) = read_file(path, &stat).ok()?;
        self.index
            .write()
            .unwrap()
            .remember(path, stat, key, hashed_at);
        Some((key, stat))
    }

    /// Runs `job` on the background worker pool; executes inline if no worker
    /// could be started or the pool is already closed.
    fn spawn_bg(&self, job: impl FnOnce() + Send + 'static) {
        let job: BgJob = Box::new(job);
        let fallback = {
            let mut guard = self.bg.lock().unwrap();
            match &mut *guard {
                BgState::Closed => Some(job),
                BgState::Uninit => {
                    let pool = BackgroundPool::new();
                    if pool.workers.is_empty() {
                        *guard = BgState::Closed;
                        Some(job)
                    } else {
                        let res = pool.submit(job).err();
                        *guard = BgState::Running(pool);
                        res
                    }
                }
                BgState::Running(pool) => {
                    if pool.workers.is_empty() {
                        Some(job)
                    } else {
                        pool.submit(job).err()
                    }
                }
            }
        };
        if let Some(job) = fallback {
            job();
        }
    }

    /// Closes the background pool and waits for all submitted jobs to finish.
    fn flush_bg(&self) {
        let prev = std::mem::replace(&mut *self.bg.lock().unwrap(), BgState::Closed);
        if let BgState::Running(pool) = prev {
            pool.join();
        }
    }

    fn is_immutable(&self, path: &Path) -> bool {
        self.immutable.iter().any(|d| path.starts_with(d))
            && !self.mutable.iter().any(|d| path.starts_with(d))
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
        } else {
            // 副本里的上层目录也有无关条目来去（访达写的 .DS_Store、编辑器的临时文件、
            // 构建时新建的文件），全比会让输入没变的单元一直存不进库：只全比路径本身，
            // 上层比设备号和 inode，目录被换成别的目录照样看得出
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
        self.count(|r| {
            r.compiled.push(Compiled {
                unit,
                why,
                package: None,
            })
        });
    }

    /// Notes that `unit`, compiled or restored here, holds a path of the
    /// checkout, `by` saying which variable it came from.
    fn bound(&self, unit: &str, package: &(String, String), by: &str) {
        let entry = Compiled {
            unit: unit.to_owned(),
            why: by.to_owned(),
            package: Some(package.clone()),
        };
        self.count(|r| r.bound.push(entry));
    }

    /// `path` as `cargo crateshare why` shows it: relative to the checkout
    /// and with `/` on every platform when it is inside, as it is otherwise.
    fn shown(&self, path: &Path) -> String {
        let rel = path
            .strip_prefix(self.roots.checkout())
            .ok()
            .or_else(|| path.is_relative().then_some(path));
        match rel {
            Some(rel) => rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
            None => path.display().to_string(),
        }
    }

    /// Why an input listed by a stored build does not match here.
    fn differs(&self, path: &Path) -> String {
        let shown = self.shown(path);
        if path.exists() {
            format!("`{shown}` changed")
        } else {
            format!("`{shown}` is missing")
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
                    // 每次在锁内重新按路径打开：若并行构建合并并 unlink 了旧日志，
                    // 复用旧 fd 会写到已解除链接的文件而丢失记录
                    let mut file = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&self.log_path)?;
                    io::Write::write_all(&mut file, &line)
                });
            if let Err(e) = logged {
                debug!("crateshare: cannot log a restored unit: {e}");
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

/// The least time between two cleanings of the store alone, started by builds
/// that stopped using entries.
const CLEAN_AFTER_BUILD_EVERY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

impl Session {
    /// Counts the size of an entry this build stored.
    fn stored(&self, entry: &Path) {
        let bytes: u64 = walk_files(entry)
            .iter()
            .filter_map(|f| fs::metadata(f).ok())
            .map(|m| m.len())
            .sum();
        self.stored_bytes
            .fetch_add(bytes, portable_atomic::Ordering::Relaxed);
    }

    /// Starts `cargo crateshare gc --auto` in the background, at most once an
    /// hour, or sooner once the builds since the last one stored more than
    /// half of what the entries no build directory uses may take. In between,
    /// a build that stopped using entries has the store alone cleaned, at
    /// most once in [`CLEAN_AFTER_BUILD_EVERY`].
    fn start_gc(&self, replaced: bool) {
        let Some(tool) = &self.gc_tool else {
            return;
        };
        let root = self.store.root();
        let read = |name: &str| -> Option<u64> {
            fs::read_to_string(root.join(name))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        let stored = self.stored_bytes.load(portable_atomic::Ordering::Relaxed);
        // 几个构建同时结束时会少记一些：只影响提前多久清理
        let added = read("gc-added").unwrap_or(0) + stored;
        let stamp = root.join("gc-stamp");
        let hour = std::time::Duration::from_secs(60 * 60);
        let due = fs::metadata(&stamp)
            .and_then(|m| m.modified())
            .map_or(true, |t| t.elapsed().map_or(true, |e| e > hour))
            || read("gc-spare").is_some_and(|spare| added > spare / 2);
        // 到期了整个清一遍（也清构建目录）；没到期但这次换下了条目，只清库，
        // 让编辑途经的版本不用等到下一次整清
        let full = due && fs::write(&stamp, b"").is_ok();
        if full {
            let _ = fs::write(root.join("gc-added"), b"0");
        } else if stored > 0 {
            let _ = fs::write(root.join("gc-added"), added.to_string());
        }
        if replaced {
            // 正在跑的 gc 看到它会再清一遍，这次起的 gc 拿不到锁也不会漏掉
            let _ = fs::write(root.join("gc-again"), b"");
        }
        // 每次清理都要走一遍整个库：连着改代码时隔几分钟才清一次，请求留在 gc-again 里，由之后的
        // 构建接着做；其间存得太多时，上面按 gc-spare 提前整清
        let after_stamp = root.join("gc-after-stamp");
        let rested = fs::metadata(&after_stamp)
            .and_then(|m| m.modified())
            .map_or(true, |t| {
                t.elapsed().map_or(true, |e| e > CLEAN_AFTER_BUILD_EVERY)
            });
        // 之前的 gc 连清五遍后留下的请求也接着做
        let asked = root.join("gc-full").exists() || (rested && root.join("gc-again").exists());
        if !full && !asked {
            return;
        }
        if !full {
            let _ = fs::write(&after_stamp, b"");
        }
        let Some(store) = self.store.root().parent() else {
            return;
        };
        let mut gc = std::process::Command::new(tool);
        gc.args(["gc", "--auto"])
            .args((!full).then_some("--after-build"))
            .arg("--store")
            .arg(store);
        if let Err(e) = spawn_background(&mut gc) {
            debug!("crateshare: cannot start cleaning the store: {e}");
        }
    }

    /// Starts `cargo crateshare warm` in the background when restored units are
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
        let mut warm = std::process::Command::new(tool);
        warm.arg("warm")
            .arg(self.roots.build())
            .arg(self.store.root());
        if let Err(e) = spawn_background(&mut warm) {
            debug!("crateshare: cannot start warming incremental caches: {e}");
        }
    }
}

/// Starts `cmd`, a `cargo crateshare` command left running after the build,
/// with no standard streams. On Windows a process inherits every handle of
/// its parent that is inheritable, as the standard streams Cargo was given
/// are: a pipe would stay open until the command ends, and whatever reads
/// Cargo's output would wait for it. They are made not inheritable first
/// (for the processes Cargo starts, the standard library makes inheritable
/// copies), and the command is kept off the terminal's console, so that
/// Ctrl-C there or closing the window does not reach it.
fn spawn_background(cmd: &mut std::process::Command) -> io::Result<()> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        use windows_sys::Win32::Foundation::{
            HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: changes a flag of this process's own standard handles.
            unsafe {
                let handle = GetStdHandle(which);
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    cmd.spawn().map(drop)
}

impl Drop for Session {
    fn drop(&mut self) {
        let prev = std::mem::replace(self.bg.get_mut().unwrap(), BgState::Closed);
        if let BgState::Running(pool) = prev {
            pool.join();
        }
        let index = self.index.get_mut().unwrap();
        if let Err(e) = index.save(&self.index_path, &|_| false) {
            debug!("crateshare: cannot save the content index: {e}");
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
                // 登记时按上一次登记的算出来
                previous: Default::default(),
                base: Default::default(),
                changed_at: 0,
                replaced: Default::default(),
                incremental_starts: self.seed.as_ref().map(|s| s.starts().to_owned()),
            };
            if let Some(seed) = &self.seed {
                seed.save_started();
            }
            Ok(self
                .store
                .register(&used, self.keep_for_undo)
                .unwrap_or_else(|e| {
                    debug!("crateshare: cannot register the build directory: {e}");
                    false
                }))
        });
        match saved {
            Ok(replaced) => self.start_gc(replaced),
            Err(e) => debug!("crateshare: cannot save the unit records: {e}"),
        }
        self.start_warm();
        let report = self.report.get_mut().unwrap();
        report.bound.sort_by(|a, b| a.unit.cmp(&b.unit));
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
    /// The unit, as `cargo crateshare why` names it.
    label: String,
    /// The package of the unit as `name` and `name@version`.
    package: (String, String),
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
    /// Whether crateshare itself injected `-Zembed-metadata=no` on this unit.
    own_no_embed_metadata: bool,
    /// Signature for recording confirmed external `rlib` `Build` entries so
    /// subsequent `check`/`clippy`/`doc` runs reuse them without affecting
    /// cold checks.
    built_dep_sig: Option<Key>,
    /// Whether every consumer of this unit in the current build graph only
    /// needs `.rmeta` (e.g. `check`/`clippy`/`doc`), allowing execution-time
    /// downgrade back to `--emit=dep-info,metadata` if full-key restore misses.
    fallback_to_check: bool,
    /// Whether [`UnitShare::start`] downgraded this unit to a metadata-only
    /// check and keyed it afresh, so it is shared as a check unit from then on.
    downgraded: bool,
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
    /// When rustc started: inputs the snapshot does not cover must not have
    /// changed since.
    since: SystemTime,
    /// Invocation timestamp written to `fingerprint_dir` before running
    /// `rustc`, used as the lower bound when detaching and freshening emitted
    /// artifacts.
    invocation_time: FileTime,
    /// Shared incremental cache `(local_dir, shared_dir, crate_name)` used by
    /// this compilation, protected by an external shared lease and healed once
    /// if rustc trips over a corrupted session before unblocking downstream.
    shared_inc: Option<(PathBuf, PathBuf, String)>,
    /// Whether this promoted `Build` unit downgraded to metadata-only `Check`
    /// at execution time after a full-key restore miss and could not be keyed
    /// again, so [`Started::finish`] must not publish partial outputs or
    /// record `built-deps`.
    degraded_to_check: bool,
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
        let own_no_embed_metadata = build_runner
            .bcx
            .target_data
            .info(unit.kind)
            .crateshare_no_embed_metadata()
            && unit.benefits_from_no_embed_metadata();
        let built_dep_sig = (!unit.pkg.package_id().source_id().is_path()
            && !unit.is_std
            && matches!(unit.mode, CompileMode::Build)
            && is_rlib_only(&unit.target))
        .then(|| {
            external_build_sig(
                unit.pkg.package_id(),
                &unit.target,
                &unit.profile,
                unit.kind,
                &unit.features,
                &unit.rustflags,
                &build_runner.bcx.rustc().verbose_version,
            )
        });
        let fallback_to_check =
            built_dep_sig.is_some() && only_rmeta_needed_in_graph(build_runner, unit);
        Ok(Some(UnitShare {
            label: label(unit),
            package: (
                unit.pkg.name().to_string(),
                format!("{}@{}", unit.pkg.name(), unit.pkg.version()),
            ),
            names_itself,
            own_no_embed_metadata,
            built_dep_sig,
            fallback_to_check,
            downgraded: false,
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
    #[tracing::instrument(skip_all)]
    pub fn start(
        mut self,
        rustc: &mut ProcessBuilder,
        invocation_time: FileTime,
    ) -> Option<Started> {
        // 先在候选副本上准备共享增量与并行前端参数，确认 pre_key 成功（即后续必然走
        // Runner 的租约执行路径）后才提交回 rustc；若查键失败返回 None，绝不让 rustc
        // 带着无租约的 -C incremental=<shared_dir> 执行
        let mut candidate = rustc.clone();
        let seed = self.session.seed.as_ref();
        let shared_inc = match seed
            .and_then(|s| Some((s, s.applies(&candidate, self.own_no_embed_metadata)?)))
        {
            Some((seed, (local_dir, shared_dir, crate_name))) => {
                seed.adapt(&mut candidate, &crate_name, &shared_dir);
                Some((local_dir, shared_dir, crate_name))
            }
            None => {
                for (from, to) in &self.session.remap {
                    let mut arg = std::ffi::OsString::from("--remap-path-prefix=");
                    arg.push(from);
                    arg.push("=");
                    arg.push(to);
                    candidate.arg(arg);
                }
                None
            }
        };
        if rustc.get_env(RUSTC_LOG).is_some() {
            // 上面已经记下它没用共用的增量缓存；不恢复也不入库，rustc 照常跑、照常打日志
            self.leave_out(
                rustc,
                "`RUSTC_LOG` is set",
                "`RUSTC_LOG` is set: rustc runs, to print its log",
            );
            return None;
        }
        self.apply_parallel_frontend(&mut candidate, shared_inc.is_some());
        let (mut pre_key, mut deps, mut sketch) = match self.pre_key(&candidate) {
            Some(k) => k,
            None => {
                self.leave_out(rustc, "not keyable", "its inputs cannot be keyed");
                return None;
            }
        };
        *rustc = candidate;
        let mut why = match self.restore(&pre_key, &deps, rustc) {
            Ok(replay) => {
                // 不可变第三方依赖命中时跳过写 sketch；路径包放后台落盘，不阻塞恢复
                if self.package_files.is_some() {
                    if let Some(path) = self.out_dir.parent().map(|p| p.join(SKETCH)) {
                        self.session.spawn_bg(move || {
                            if let Ok(bytes) = serde_json::to_vec(&sketch) {
                                let _ = paths::write(&path, bytes);
                            }
                        });
                    }
                }
                return Some(self.started(
                    pre_key,
                    deps,
                    Some(replay),
                    None,
                    rustc,
                    invocation_time,
                    None,
                    false,
                ));
            }
            Err(why) => why,
        };
        if self.fallback_to_check {
            // 仅需 `.rmeta` 的 check/clippy/doc 在完整键未命中或校验失败时原地退回
            // `--emit=dep-info,metadata`，绝不把冷检查变成冷编译或打包缺失静态库
            self.clear_non_check_outputs();
            degrade_rustc_to_check(
                rustc,
                self.own_no_embed_metadata,
                self.session.nightly,
                self.session.user_bootstrap,
            );
            // 退回后只产出 `.rmeta` 与 dep-info，从这里起按普通检查单元共享：用退回后的参数另算一把键，
            // 先恢复、未命中就编完入库。否则这个单元只检查、不入库，每个新目录都要重新检查一遍。
            // 它不是 Build 条目，不能记 `built-deps`，也不能要求 `.rlib`
            self.fallback_to_check = false;
            self.downgraded = true;
            self.built_dep_sig = None;
            self.outputs.retain(|(name, _)| name.ends_with(".rmeta"));
            let Some((check_key, check_deps, check_sketch)) = self.pre_key(rustc) else {
                // 退回后的键算不出：和以前一样只检查、不入库
                self.session.compiled(&self.label, why);
                return Some(self.started(
                    pre_key,
                    deps,
                    None,
                    None,
                    rustc,
                    invocation_time,
                    None,
                    true,
                ));
            };
            (pre_key, deps, sketch) = (check_key, check_deps, check_sketch);
            why = match self.restore(&pre_key, &deps, rustc) {
                Ok(replay) => {
                    return Some(self.started(
                        pre_key,
                        deps,
                        Some(replay),
                        None,
                        rustc,
                        invocation_time,
                        None,
                        false,
                    ));
                }
                Err(why) => why,
            };
        }
        let lock = self.session.store.lock(&pre_key).ok();
        if lock.as_ref().is_some_and(|l| l.waited) {
            // 另一个构建刚编完同一个单元：多半已经入库
            match self.restore(&pre_key, &deps, rustc) {
                Ok(replay) => {
                    if self.package_files.is_some() {
                        if let Some(path) = self.out_dir.parent().map(|p| p.join(SKETCH)) {
                            self.session.spawn_bg(move || {
                                if let Ok(bytes) = serde_json::to_vec(&sketch) {
                                    let _ = paths::write(&path, bytes);
                                }
                            });
                        }
                    }
                    return Some(self.started(
                        pre_key,
                        deps,
                        Some(replay),
                        None,
                        rustc,
                        invocation_time,
                        None,
                        false,
                    ));
                }
                Err(again) => why = again,
            }
        }
        let previous = self.swap_sketch(&sketch);
        if why == NOT_STORED {
            why = self.explain(previous.as_ref(), &sketch);
        }
        self.session.compiled(&self.label, why);
        Some(self.started(
            pre_key,
            deps,
            None,
            lock,
            rustc,
            invocation_time,
            shared_inc,
            false,
        ))
    }

    /// Leaves the unit out of the store, counted as `counted`, with `why` it
    /// is compiled here: `rustc` gets the stable options only, and is
    /// downgraded to a metadata-only check when that is all the graph needs.
    fn leave_out(&self, rustc: &mut ProcessBuilder, counted: &'static str, why: &str) {
        for (from, to) in &self.session.remap {
            let mut arg = std::ffi::OsString::from("--remap-path-prefix=");
            arg.push(from);
            arg.push("=");
            arg.push(to);
            rustc.arg(arg);
        }
        if self.fallback_to_check {
            self.clear_non_check_outputs();
            degrade_rustc_to_check(
                rustc,
                self.own_no_embed_metadata,
                self.session.nightly,
                self.session.user_bootstrap,
            );
        }
        self.session
            .count(|r| *r.not_published.entry(counted).or_default() += 1);
        self.session.compiled(&self.label, why.to_owned());
    }

    /// Injects `-Zthreads=N` for parallel frontend compilation when enabled
    /// and safe (no wrapper, no user `RUSTC_BOOTSTRAP`, no `@argfile` or
    /// foreign `-Z` flags).
    fn apply_parallel_frontend(&self, rustc: &mut ProcessBuilder, own_shared_inc: bool) {
        let threads = self.session.parallel_frontend;
        if threads <= 1
            || self.session.user_bootstrap
            || rustc.get_program() != self.session.rustc_path.as_os_str()
            || !seed::has_only_own_unstable_args(rustc, self.own_no_embed_metadata, own_shared_inc)
        {
            return;
        }
        let args: Vec<&str> = match rustc.get_args().map(|a| a.to_str()).collect() {
            Some(v) => v,
            None => return,
        };
        let mut crate_name = None;
        let mut has_allow_features = false;
        let mut has_threads = false;
        let mut i = 0;
        while i < args.len() {
            let a = args[i];
            if a == "--crate-name" {
                crate_name = args.get(i + 1).copied();
            } else if let Some(n) = a.strip_prefix("--crate-name=") {
                crate_name = Some(n);
            } else if a == "-Zallow-features="
                || (a == "-Z" && args.get(i + 1).copied() == Some("allow-features="))
            {
                has_allow_features = true;
            } else if a.starts_with("-Zthreads=")
                || (a == "-Z" && args.get(i + 1).is_some_and(|v| v.starts_with("threads=")))
            {
                has_threads = true;
            }
            i += 1;
        }
        if has_threads {
            return;
        }
        let Some(crate_name) = crate_name.map(str::to_owned) else {
            return;
        };
        let bootstrap_ok = match rustc.get_env("RUSTC_BOOTSTRAP") {
            None => true,
            Some(v) => v == crate_name.as_str(),
        };
        if !bootstrap_ok {
            return;
        }
        rustc.arg(format!("-Zthreads={threads}"));
        if !self.session.nightly {
            if !has_allow_features {
                rustc.arg("-Zallow-features=");
            }
            rustc.env("RUSTC_BOOTSTRAP", crate_name);
        }
    }

    /// Removes any pre-existing or partially restored non-metadata output files
    /// (such as `.rlib`) before running a downgraded metadata-only `Check`, so
    /// a subsequent `cargo build` will always see the missing `.rlib` as stale.
    fn clear_non_check_outputs(&self) {
        for (name, _) in &self.outputs {
            if !name.ends_with(".rmeta") && name != &self.dep_info {
                let _ = fs::remove_file(self.out_dir.join(name));
            }
        }
    }

    #[tracing::instrument(skip_all)]
    #[expect(clippy::too_many_arguments, reason = "unit execution state")]
    fn started(
        self,
        pre_key: Key,
        deps: Vec<String>,
        replay: Option<Replay>,
        lock: Option<UnitLock>,
        rustc: &ProcessBuilder,
        invocation_time: FileTime,
        shared_inc: Option<(PathBuf, PathBuf, String)>,
        degraded_to_check: bool,
    ) -> Started {
        let mut snapshot = Snapshot::new();
        if replay.is_none() && !degraded_to_check {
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
            since: SystemTime::now(),
            invocation_time,
            shared_inc,
            degraded_to_check,
        }
    }

    /// The key of the unit before its inputs are known: the rustc
    /// invocation with checkout paths normalized and dependencies replaced
    /// by the content of their artifacts.
    #[tracing::instrument(skip_all)]
    fn pre_key(&self, rustc: &ProcessBuilder) -> Option<(Key, Vec<String>, Sketch)> {
        let session = &self.session;
        let mut deps = Vec::new();
        let mut sketch = Sketch::default();
        let roots = &session.roots;
        let norm = |s: &OsStr| -> Option<String> { Some(roots.normalize(s.to_str()?)) };
        let mut h = KeyHasher::new("crateshare unit");
        h.str(&session.rustc_version);
        let mut toolchain = KeyHasher::new("toolchain");
        toolchain.str(&session.rustc_version);
        // 带 Cargo 的版本，不带它装在哪（见 locates_cargo）
        let cargo = concat!("cargo ", env!("CARGO_PKG_VERSION"));
        h.str(cargo);
        toolchain.str(cargo);

        let program = Path::new(rustc.get_program());
        let through_wrapper = program != session.rustc_path;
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
            if !VOLATILE_ENV.contains(&name.as_str()) && !locates_cargo(name, through_wrapper) {
                flags.str(name);
                // 和键一样：经 wrapper 时 CARGO 按原样记
                let value = match value.as_deref() {
                    Some(v) if name == crate::CARGO_ENV => v.to_str().map(str::to_owned),
                    v => v.and_then(norm),
                };
                flags.str(&value.unwrap_or_default());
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
        // 只有要链接的单元才用得到 PATH 里的程序
        let path = links.then(|| rustc.get_env("PATH")).flatten();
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
                    self.hash_link_arg(&mut h, v, path.as_deref());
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
                        self.hash_link_arg(&mut h, c, path.as_deref());
                    }
                }
            }
        }

        for (name, value) in rustc.get_envs() {
            if VOLATILE_ENV.contains(&name.as_str()) || locates_cargo(name, through_wrapper) {
                continue;
            }
            h.str(name);
            match value {
                // 经 wrapper 时 CARGO 按原样计入：装在副本里的 Cargo 换算后会相同
                Some(v) if name == crate::CARGO_ENV => h.str(v.to_str()?),
                Some(v) => h.str(&norm(v)?),
                None => h.str("\u{0}unset"),
            };
        }
        for name in RUSTC_ENV {
            if rustc.get_envs().contains_key(*name) {
                continue;
            }
            h.str(name);
            match rustc.get_env(name) {
                Some(v) => h.str(&norm(&v)?),
                None => h.str("\u{0}unset"),
            };
        }
        if links && !rustc.get_envs().contains_key("PATH") {
            h.str("PATH");
            match &path {
                Some(v) => h.str(&roots.normalize(session.path_programs(v.to_str()?))),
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
            Some(root) => self.session.shown(&root.join(rel)),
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
    /// their `.rlib`, possibly still being written, is left out. So is a
    /// dynamic library in a directory of this build where no unit is a
    /// Rust `dylib`: a `cdylib`, which rustc never links (it looks for
    /// crates in these directories), and which on macOS names its own path.
    /// Those of other directories are kept. A directory that does not exist
    /// holds none.
    fn artifacts(&self, dir: &Path, links: bool) -> Option<Vec<(String, Key)>> {
        // 每次重读目录并对每个产物文件核对 Stat（命中 ContentIndex 读锁免重算 BLAKE3），
        // 避免原地改写或低精度文件系统同秒替换目录项导致目录 mtime 捷径读到过期摘要
        let rust_dylib = !self.session.no_rust_dylib.contains(dir);
        let mut out = Vec::new();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            // 带 `--target` 的单元还有一个本机产物目录，按单元分目录后它通常不存在，rustc 也只是跳过
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(out),
            Err(_) => return None,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(OsStr::to_str).unwrap_or("");
            let wanted = match ext {
                "rmeta" => true,
                "so" | "dylib" | "dll" => links && rust_dylib,
                "rlib" | "a" | "lib" => links,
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
    fn hash_link_arg(&self, h: &mut KeyHasher, codegen: &str, path: Option<&OsStr>) {
        let Some((opt, value)) = codegen.split_once('=') else {
            return;
        };
        if opt == "linker" {
            // 只写了名字的链接器按 PATH 找，记找到的那个
            let found = path
                .and_then(OsStr::to_str)
                .filter(|_| Path::new(value).components().count() == 1)
                .and_then(|path| script::find_program(value, path));
            if let Some(found) = &found {
                h.str(&self.session.roots.normalize(&found.to_string_lossy()));
            }
            let linker = found.as_deref().unwrap_or(Path::new(value));
            if let Some((key, _)) = self.session.hash(linker) {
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
    #[tracing::instrument(skip_all)]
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
            if let Some(sig) = &self.built_dep_sig
                && entry.manifest.bound.is_none()
                && let Some(rel) = session.store.relative(&entry.dir)
            {
                let _ = session.store.record_built_dep(sig, &rel);
            }
            match self.restore_entry(&entry) {
                Ok(replay) => {
                    session.count(|r| r.restored += 1);
                    if m.bound.is_some() {
                        let by = m.bound_by.as_deref().unwrap_or(BOUND_BY_UNKNOWN);
                        session.bound(&self.label, &self.package, by);
                    }
                    debug!("crateshare: restored {}", entry.dir.display());
                    self.list_warm(&entry, rustc);
                    self.preload(&entry, rustc);
                    return Ok(replay);
                }
                Err(e) => {
                    // 换下一个条目；都不行就照常编译，rustc 会覆盖恢复了一半的文件
                    debug!("crateshare: cannot restore {}: {e}", entry.dir.display());
                    miss.get_or_insert_with(|| "the stored build cannot be restored".to_owned());
                }
            }
        }
        Err(miss.unwrap_or_else(|| NOT_STORED.to_owned()))
    }

    /// Loads a procedural macro just restored from `entry` in the
    /// background, on macOS. The system checks a library the first time a
    /// file is loaded, about 0.2 s for each; restored files are new ones,
    /// so the first compile using a dozen of them would wait seconds. The
    /// check is kept per file and taken by rustc later, and checks run side
    /// by side in separate processes, so loading each in its own process now
    /// takes them off the next compile.
    fn preload(&self, entry: &Entry, rustc: &ProcessBuilder) {
        if !cfg!(target_os = "macos") {
            return;
        }
        let args = rustc.get_args().collect::<Vec<_>>();
        let proc_macro = args
            .windows(2)
            .any(|w| w[0] == "--crate-type" && w[1] == "proc-macro");
        let Some(tool) = self.session.gc_tool.as_ref().filter(|_| proc_macro) else {
            return;
        };
        let libraries = entry
            .manifest
            .files
            .iter()
            .filter(|(name, _)| name.ends_with(std::env::consts::DLL_SUFFIX));
        for (name, _) in libraries {
            let mut load = std::process::Command::new(tool);
            load.arg("preload").arg(self.out_dir.join(name));
            if let Err(e) = spawn_background(&mut load) {
                debug!("crateshare: cannot preload `{name}`: {e}");
            }
        }
    }

    /// Lists a unit just restored from `entry` to be compiled again in the
    /// background, when rustc compiles it incrementally: it comes without
    /// its incremental cache, see [`crateshare_store::warm`].
    #[tracing::instrument(skip_all)]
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
        let mut incremental = None;
        let mut links = false;
        for (i, arg) in args.iter().enumerate() {
            let codegen = match arg.strip_prefix("-C") {
                Some("") => args.get(i + 1).map(String::as_str),
                other => other,
            };
            if let Some(dir) = codegen.and_then(|c| c.strip_prefix("incremental=")) {
                incremental = Some(dir);
            }
            // 只检查不生成代码的单元（check、clippy）不预热：再编一次也便宜
            links |= arg
                .strip_prefix("--emit=")
                .is_some_and(|kinds| kinds.split(',').any(|k| k == "link"));
        }
        let (Some(incremental), true) = (incremental, links) else {
            return;
        };
        // 指向库内 shared-incremental 桶的单元绝不排入后台 warm 队列：既无需预热，
        // 也彻底杜绝旧版 v3 `cargo-crateshare warm` 无租约写入 v4 共享桶的跨版本竞态
        let inc_path = Path::new(incremental);
        if inc_path.starts_with(
            session
                .store
                .root()
                .join(crateshare_store::incremental::SHARED),
        ) || crateshare_store::incremental::shared_store_root_of(inc_path).is_some()
        {
            return;
        }
        // 这个副本已经有这个 crate 的增量缓存（撤销、切分支后恢复的）就不预热：
        // 下次编辑时 rustc 照样复用其中没变的部分，再编一遍只是和编辑抢 CPU
        let crate_name = args
            .iter()
            .position(|a| a == "--crate-name")
            .and_then(|i| args.get(i + 1));
        if crate_name.is_some_and(|name| has_incremental_cache(inc_path, name)) {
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
            Err(e) => debug!("crateshare: cannot list {name} to warm: {e}"),
        }
    }

    /// Whether every input `entry` lists has the same content here, and
    /// every environment variable it read the same value.
    #[tracing::instrument(skip_all)]
    fn verify(&self, entry: &Entry, rustc: &ProcessBuilder) -> Result<(), String> {
        let session = &self.session;
        let m = &entry.manifest;
        if let Some(bound) = &m.bound {
            if Path::new(bound) != session.roots.checkout() {
                return Err(match &m.bound_by {
                    Some(by) => format!("the stored build names another checkout's path: {by}"),
                    None => "the stored build names another checkout's path".to_owned(),
                });
            }
        }
        for input in &m.inputs {
            let path = session.roots.denormalize_path(&input.path);
            let same = match &input.hash {
                // 只核存在的输入必须还在不可变目录里：旧规则下记的可能不是
                None => path.exists() && session.is_immutable(&path),
                Some(hex) => session
                    .hash(&path)
                    .is_some_and(|(key, _)| key.to_hex() == *hex),
            };
            if !same {
                debug!(
                    "crateshare: {} differs from {}",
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
    #[tracing::instrument(skip_all)]
    fn restore_entry(&self, entry: &Entry) -> io::Result<Replay> {
        let session = &self.session;
        let m = &entry.manifest;
        let differs = |name: &str| io::Error::other(format!("`{name}` differs from its hash"));
        let mut checked = BTreeMap::new();
        for (name, hex) in &m.files {
            if m.dep_info.as_deref() == Some(name.as_str()) {
                continue;
            }
            let dst = self.out_dir.join(name);
            let before = Stat::of(&entry.file(name))?;
            entry.restore_file(name, &dst)?;
            // 恢复出来的产物要比它依赖的产物新，否则下次构建会判过期
            filetime::set_file_mtime(&dst, FileTime::now())?;
            // 核对过的哈希记进索引，下游算键时不用再读
            let (key, hashed_at) = restored_key(entry, name, hex, &dst)?;
            if Stat::of(&entry.file(name))? == before {
                checked.insert(name.clone(), before);
            }
            session
                .index
                .write()
                .unwrap()
                .remember(&dst, Stat::of(&dst)?, key, hashed_at);
        }
        if let Some(name) = &m.dep_info {
            let before = Stat::of(&entry.file(name))?;
            let bytes = fs::read(entry.file(name))?;
            let listed = m.files.iter().find(|(n, _)| n == name).map(|(_, h)| h);
            if listed != Some(&hash_bytes(&bytes).to_hex()) {
                return Err(differs(name));
            }
            if Stat::of(&entry.file(name))? == before {
                checked.insert(name.clone(), before);
            }
            let text = String::from_utf8(bytes).map_err(io::Error::other)?;
            fs::write(self.out_dir.join(name), session.roots.denormalize(&text))?;
        }
        // 旧条目没有 stat：这次核对过的记下来，下次不用重读
        let _ = entry.save_stats(checked);
        let lines = |v: &[String]| v.iter().map(|l| session.roots.denormalize(l)).collect();
        Ok(Replay {
            stdout: lines(&m.stdout),
            stderr: lines(&m.stderr),
        })
    }
}

/// The content key of `dst`, just restored from output file `name` of
/// `entry`, which lists `hex` for it, and when it was known: from the
/// entry's stats when its stored copy did not change, which the restored
/// clone holds the bytes of, otherwise by reading `dst`. Fails when `dst`
/// differs from `hex`.
fn restored_key(entry: &Entry, name: &str, hex: &str, dst: &Path) -> io::Result<(Key, i128)> {
    if entry.unchanged(name) {
        if let Some(key) = Key::from_hex(hex) {
            // 晚于刚设的修改时间：内容索引只认修改之后才得出的哈希
            return Ok((key, now_nanos()));
        }
    }
    let (key, hashed_at) = read_file(dst, &Stat::of(dst)?)?;
    if key.to_hex() != hex {
        return Err(io::Error::other(format!("`{name}` differs from its hash")));
    }
    Ok((key, hashed_at))
}

/// Puts back the outputs a killed `cargo crateshare warm` left aside in one of
/// the profile directories `dirs` of this build, see
/// [`crateshare_store::warm`]. Called holding the locks of those
/// directories, so no `warm` is between moving outputs aside and putting
/// them back there, and before the units restored from a store that is gone
/// are forgotten, so that those put back are forgotten too. Those of another
/// profile are left to its builds, or to the next `warm`. When they can be
/// neither put back nor removed, [`check_warm`] stops the build.
fn recover_warm(build: &Path, dirs: &[String]) {
    let path = build.join("crateshare").join("warm-journal");
    let journal = match Journal::read(&path) {
        Ok(Some(journal)) => journal,
        Ok(None) => return,
        // 读不出就不知道挪开了什么：不能往下判新鲜
        Err(e) => {
            *WARM_LEFT.lock().unwrap() = Some(format!(
                "crateshare: cannot read `{}`, the journal of a background `cargo crateshare warm`: \
                 {e}; remove the build directory and build again",
                path.display()
            ));
            return;
        }
    };
    let lock = Path::new(&journal.lock);
    if !dirs
        .iter()
        .any(|d| build.join(d).join(".cargo-build-lock") == lock)
    {
        return;
    }
    // 放不回去就把这个单元的输出全删掉，让它重编
    if !journal.recover(&path) && !journal.discard(&path) {
        *WARM_LEFT.lock().unwrap() = Some(format!(
            "crateshare: cannot put back, nor remove, the outputs a background \
             `cargo crateshare warm` moved aside in `{}`; remove that directory and build again",
            journal.out_dir.display()
        ));
    }
}

/// Why what a killed `warm` left could not be dealt with, if it could not.
static WARM_LEFT: Mutex<Option<String>> = Mutex::new(None);

/// Stops the build before cargo checks which units are fresh, when
/// [`recover_warm`] could not put back or remove what a killed `warm` left:
/// what rustc wrote must not be taken for fresh.
pub fn check_warm(_build_runner: &BuildRunner<'_, '_>) -> CargoResult<()> {
    if let Some(msg) = WARM_LEFT.lock().unwrap().take() {
        anyhow::bail!(msg);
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

/// The object files rustc leaves beside what it compiles for an Apple
/// target, `<crate>[-<hash>].<codegen unit>.<session>.rcgu.o`, one set per
/// compilation: each names its own session, so they pile up. Programs
/// linked with a library name the copies inside it (`lib.rlib(member.o)`)
/// for debuggers, so those beside a library go; the debug info of a program
/// or a dynamic library names those of its last compilation, so only older
/// ones go.
pub enum LooseObjects {
    /// Beside a library: all of them, by prefix.
    All(String),
    /// Beside a linked crate: those of other sessions than the one that
    /// compiled it last, by prefix.
    Older(String),
}

/// What `unit` leaves beside its outputs, see [`LooseObjects`]. `None` when
/// it leaves nothing, or the store is not used.
pub fn loose_objects(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<Option<LooseObjects>> {
    let apple = build_runner
        .bcx
        .target_data
        .short_name(&unit.kind)
        .contains("-apple-");
    if !matches!(unit.mode, CompileMode::Build | CompileMode::Test)
        || !apple
        || Session::get(build_runner)?.is_none()
    {
        return Ok(None);
    }
    let name = unit.target.crate_name();
    let prefix = match build_runner.files().metadata(unit).c_extra_filename() {
        Some(extra) => format!("{name}-{extra}."),
        None => format!("{name}."),
    };
    let library = unit.mode == CompileMode::Build
        && unit
            .target
            .rustc_crate_types()
            .iter()
            .all(|t| matches!(t, CrateType::Lib | CrateType::Rlib));
    Ok(Some(if library {
        LooseObjects::All(prefix)
    } else {
        LooseObjects::Older(prefix)
    }))
}

impl LooseObjects {
    fn prefix(&self) -> &str {
        match self {
            LooseObjects::All(p) | LooseObjects::Older(p) => p,
        }
    }

    /// The object files of the unit in `dir`, by name.
    pub fn list(&self, dir: &Path) -> BTreeSet<String> {
        let prefix = self.prefix();
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with(prefix) && n.ends_with(".rcgu.o"))
            .collect()
    }

    /// Removes those of the object files in `dir` that go, once rustc
    /// compiled the unit; `before` lists those there before it ran.
    pub fn remove(&self, dir: &Path, before: &BTreeSet<String>) {
        let now = self.list(dir);
        let session = |n: &str| {
            n.strip_suffix(".rcgu.o")?
                .rsplit_once('.')
                .map(|(_, s)| s.to_owned())
        };
        // 这次编出来的会话：只认这次新出现的名字；没有新名字就一个不删
        let current: BTreeSet<String> = match self {
            LooseObjects::All(_) => BTreeSet::new(),
            LooseObjects::Older(_) => now.difference(before).filter_map(|n| session(n)).collect(),
        };
        if matches!(self, LooseObjects::Older(_)) && current.is_empty() {
            return;
        }
        for name in &now {
            if session(name).is_some_and(|s| current.contains(&s)) {
                continue;
            }
            let _ = fs::remove_file(dir.join(name));
        }
    }
}

/// Marks the directory of `unit` used by this build, fresh or not:
/// `cargo crateshare gc` removes the unit directories of a build directory that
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
        let cwd = cmd.get_cwd().map(Path::to_path_buf);
        let invocation_time = started.invocation_time;
        let mut handle_stdout = |line: &str| {
            started.stdout.borrow_mut().push(line.to_owned());
            on_stdout_line(line)
        };
        let mut handle_stderr = |line: &str| {
            // 在转发 --json=artifacts 放行流水线下游之前先拆硬链接并校准时间
            detach_from_artifact_line(line, cwd.as_deref(), invocation_time);
            started.stderr.borrow_mut().push(line.to_owned());
            on_stderr_line(line)
        };
        let res = if let Some((local_dir, shared_dir, crate_name)) = &started.shared_inc {
            let store_root = started.share.session.store.root();
            exec_with_shared_incremental(
                store_root,
                local_dir,
                shared_dir,
                crate_name,
                cmd,
                &mut |c, out, err| self.inner.exec(c, id, target, mode, out, err),
                &mut handle_stdout,
                &mut handle_stderr,
            )
        } else {
            self.inner.exec(
                cmd,
                id,
                target,
                mode,
                &mut handle_stdout,
                &mut handle_stderr,
            )
        };
        if res.is_ok() {
            // rustc 退出前保存增量会话时会把 out/ 下的 .rmeta 再次硬链接进新会话，
            // 这里无条件复查全部预期产物并兜底解链、校准时间
            detach_outputs(
                &started.share.out_dir,
                &started.share.outputs,
                invocation_time,
            );
        }
        res
    }
}

/// Ensures `path` (when it is a regular file) is a checkout-private copy
/// (`nlink == 1`) whose modification time is not earlier than
/// `invocation_time`.
///
/// When `rustc` reuses an incremental session from a shared cache, it may
/// hard-link an older `metadata.rmeta` into this checkout's `out/` directory,
/// preserving both the shared inode and its stale `mtime`. Replacing it with
/// a same-directory copy (CoW clone on APFS/Btrfs/XFS) breaks the link and
/// clamps `mtime` to `max(orig_mtime, invocation_time)` so downstream crates
/// detect the update without advancing fresh timestamps past pipelined builds.
fn detach_and_freshen(path: &Path, invocation_time: FileTime) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.file_type().is_file() {
        return;
    }
    let orig_mtime = FileTime::from_last_modification_time(&meta);
    let hard_linked = is_hard_linked(path, &meta);
    let stale_mtime = orig_mtime < invocation_time;
    if !hard_linked && !stale_mtime {
        return;
    }
    let target_mtime = if stale_mtime {
        invocation_time
    } else {
        orig_mtime
    };
    if !hard_linked {
        // 已经是独立 inode 时直接调整修改时间，避免非 CoW 文件系统上多余复制大产物
        if filetime::set_file_mtime(path, target_mtime).is_ok() {
            return;
        }
    }
    if let Err(e) = copy_replace_with_mtime(path, target_mtime) {
        debug!(
            "crateshare: failed to detach and freshen {}: {e}",
            path.display()
        );
    }
}

/// Handles a single `--json=artifacts` stderr line from `rustc`, detaching and
/// freshening the emitted artifact before the line is forwarded to Cargo to
/// unblock pipelined downstream units.
fn detach_from_artifact_line(line: &str, cwd: Option<&Path>, invocation_time: FileTime) {
    let Some(event) = parse_artifact_notification(line) else {
        return;
    };
    if !event.blocks_retry {
        return;
    }
    let path = match cwd {
        Some(cwd) => cwd.join(&event.artifact),
        None => PathBuf::from(&event.artifact),
    };
    detach_and_freshen(&path, invocation_time);
}

/// Post-exec fallback pass ensuring every emitted output file in `out_dir` is
/// detached from shared incremental caches and has `mtime >= invocation_time`.
fn detach_outputs(out_dir: &Path, outputs: &[(String, bool)], invocation_time: FileTime) {
    for (name, _) in outputs {
        detach_and_freshen(&out_dir.join(name), invocation_time);
    }
}

#[cfg(unix)]
fn is_hard_linked(_path: &Path, meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() > 1
}

#[cfg(windows)]
fn is_hard_linked(path: &Path, _meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, GetFileInformationByHandle,
    };
    let Ok(file) = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)
    else {
        return false;
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` is a valid open handle and `info` is a stack local of the expected size.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    // 查不出链接数时保守当成硬链接，退回拷贝解链
    ok == 0 || info.nNumberOfLinks > 1
}

#[cfg(not(any(unix, windows)))]
fn is_hard_linked(_path: &Path, _meta: &fs::Metadata) -> bool {
    false
}

fn copy_replace_with_mtime(path: &Path, target_mtime: FileTime) -> io::Result<()> {
    static NEXT_DETACH: portable_atomic::AtomicU64 = portable_atomic::AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return Ok(());
    };
    let seq = NEXT_DETACH.fetch_add(1, portable_atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{name}.crateshare-detach-{}-{seq}",
        std::process::id()
    ));
    let res = (|| -> io::Result<()> {
        fs::copy(path, &tmp)?;
        ensure_writable(&tmp)?;
        filetime::set_file_mtime(&tmp, target_mtime)?;
        replace_file(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn ensure_writable(path: &Path) -> io::Result<()> {
    let mut perm = fs::metadata(path)?.permissions();
    if !perm.readonly() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perm.set_mode(perm.mode() | 0o200);
    }
    #[cfg(not(unix))]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "only the owner's bit on Windows"
    )]
    perm.set_readonly(false);
    fs::set_permissions(path, perm)
}

fn replace_file(tmp: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dst)
    }
    #[cfg(windows)]
    {
        let mut last = None;
        for attempt in 0..4 {
            match fs::rename(tmp, dst) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt < 3 => {
                    last = Some(e);
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other("rename failed")))
    }
}

#[cfg(unix)]
fn attach_lease_to_cmd(
    cmd: &ProcessBuilder,
    lease: &crateshare_store::incremental::SharedIncLease,
) -> Option<ProcessBuilder> {
    let fds = lease.try_clone_fds().ok()?;
    let mut leased = cmd.clone();
    leased.inherit_fds(fds);
    Some(leased)
}

/// Whether a lease taken for a rustc stays held until that rustc ends, even
/// if Cargo is killed: on Unix rustc inherits it, on Windows rustc is killed
/// with Cargo by Cargo's job object.
fn lease_follows_rustc() -> bool {
    cfg!(unix) || crate::util::job::children_die_with_cargo()
}

#[cfg(not(unix))]
fn attach_lease_to_cmd(
    cmd: &ProcessBuilder,
    _lease: &crateshare_store::incremental::SharedIncLease,
) -> Option<ProcessBuilder> {
    // rustc 不继承锁：Cargo 拿着租约等 rustc 退出，Cargo 被杀时作业对象连 rustc 一起结束
    lease_follows_rustc().then(|| cmd.clone())
}

/// Runs `rustc` under the external shared incremental bucket lease,
/// passing the lease descriptors to the spawned child on Unix via `pre_exec`
/// so the lease stays held even if Cargo is killed (on Windows the child is
/// killed with Cargo instead, see [`lease_follows_rustc`]). Forwards `--json=artifacts`
/// notifications in real time while buffering diagnostics so a pre-downstream
/// ICE or corrupted incremental session can heal once (exclusively clearing
/// the crate's shared cache when idle, or falling back to `local_dir` without
/// touching shared caches when busy).
#[expect(clippy::too_many_arguments, reason = "shared incremental exec context")]
fn exec_with_shared_incremental(
    store_root: &Path,
    local_dir: &Path,
    shared_dir: &Path,
    crate_name: &str,
    cmd: &ProcessBuilder,
    run_once: &mut dyn FnMut(
        &ProcessBuilder,
        &mut dyn FnMut(&str) -> CargoResult<()>,
        &mut dyn FnMut(&str) -> CargoResult<()>,
    ) -> CargoResult<()>,
    emit_stdout: &mut dyn FnMut(&str) -> CargoResult<()>,
    emit_stderr: &mut dyn FnMut(&str) -> CargoResult<()>,
) -> CargoResult<()> {
    let leased = crateshare_store::incremental::lock_shared_bucket_shared(store_root, shared_dir)
        .ok()
        .and_then(|lease| attach_lease_to_cmd(cmd, &lease).map(|c| (lease, c)));
    let Some((lease, leased_cmd)) = leased else {
        let private_cmd = seed::redirect_incremental(cmd, local_dir);
        return run_once(&private_cmd, emit_stdout, emit_stderr);
    };
    let mut out_lines = Vec::new();
    let mut err_lines = Vec::new();
    let mut downstream_unblocked = false;
    let first = run_once(
        &leased_cmd,
        &mut |line| {
            out_lines.push(line.to_owned());
            Ok(())
        },
        &mut |line| {
            if let Some(event) = parse_artifact_notification(line) {
                if event.blocks_retry {
                    downstream_unblocked = true;
                }
                return emit_stderr(line);
            }
            err_lines.push(line.to_owned());
            Ok(())
        },
    );
    // 先释放父进程持有的 cmd 克隆句柄与租约，再尝试拿独占桶锁清理；若有并发进程正在用同桶，
    // 绝不删共享缓存，改回退到本副本私有增量目录重试
    drop(leased_cmd);
    drop(lease);
    let res = if first.is_err() && !downstream_unblocked && looks_like_incremental_error(&err_lines)
    {
        match seed::clear_crate_cache(store_root, shared_dir, crate_name) {
            seed::ClearResult::Cleared => {
                debug!(
                    "crateshare: cleared shared incremental cache for `{crate_name}` \
                     after compiler failure; retrying once"
                );
                out_lines.clear();
                err_lines.clear();
                let retry_leased = crateshare_store::incremental::lock_shared_bucket_shared(
                    store_root, shared_dir,
                )
                .ok()
                .and_then(|l| attach_lease_to_cmd(cmd, &l).map(|c| (l, c)));
                let (retry_lease, retry_cmd) = match retry_leased {
                    Some((l, c)) => (Some(l), c),
                    None => (None, seed::redirect_incremental(cmd, local_dir)),
                };
                let r = run_once(
                    &retry_cmd,
                    &mut |line| {
                        out_lines.push(line.to_owned());
                        Ok(())
                    },
                    &mut |line| {
                        if parse_artifact_notification(line).is_some() {
                            return emit_stderr(line);
                        }
                        err_lines.push(line.to_owned());
                        Ok(())
                    },
                );
                drop(retry_cmd);
                drop(retry_lease);
                r
            }
            seed::ClearResult::Busy => {
                debug!(
                    "crateshare: shared incremental bucket busy while healing \
                     `{crate_name}`; retrying in private incremental dir"
                );
                out_lines.clear();
                err_lines.clear();
                let private_cmd = seed::redirect_incremental(cmd, local_dir);
                run_once(
                    &private_cmd,
                    &mut |line| {
                        out_lines.push(line.to_owned());
                        Ok(())
                    },
                    &mut |line| {
                        if parse_artifact_notification(line).is_some() {
                            return emit_stderr(line);
                        }
                        err_lines.push(line.to_owned());
                        Ok(())
                    },
                )
            }
            seed::ClearResult::Nothing => first,
        }
    } else {
        first
    };
    for line in &out_lines {
        emit_stdout(line)?;
    }
    for line in &err_lines {
        emit_stderr(line)?;
    }
    res
}

/// Parsed `--json=artifacts` notification from `rustc`.
struct ArtifactNotificationEvent {
    artifact: String,
    blocks_retry: bool,
}

/// Parses a `--json=artifacts` notification from `rustc`, matching Cargo's own
/// `ArtifactNotification` schema. Returns `Some` for artifact messages, where
/// `blocks_retry` is `true` only once an output that can unblock downstream or
/// produce linked artifacts is emitted (not `dep-info`, which rustc emits
/// before type-checking / ICE).
fn parse_artifact_notification(line: &str) -> Option<ArtifactNotificationEvent> {
    #[derive(Deserialize)]
    struct ArtifactNotification<'a> {
        #[serde(borrow)]
        artifact: Cow<'a, str>,
        #[serde(borrow)]
        emit: Option<Cow<'a, str>>,
    }
    let trimmed = line.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let msg = serde_json::from_str::<ArtifactNotification<'_>>(trimmed).ok()?;
    let blocks_retry = msg.artifact.ends_with(".rmeta") || msg.emit.as_deref() != Some("dep-info");
    Some(ArtifactNotificationEvent {
        artifact: msg.artifact.into_owned(),
        blocks_retry,
    })
}

/// Whether `rustc`'s stderr indicates an internal compiler error or a
/// corrupted incremental compilation session where clearing the crate's shared
/// incremental cache and retrying once can recover. Avoids matching ordinary
/// diagnostics or CLI argument errors that merely mention words like `corrupt`.
fn looks_like_incremental_error(stderr: &[String]) -> bool {
    #[derive(Deserialize)]
    struct JsonDiag<'a> {
        #[serde(borrow)]
        level: Option<Cow<'a, str>>,
        #[serde(borrow)]
        message: Option<Cow<'a, str>>,
        code: Option<serde::de::IgnoredAny>,
        spans: Option<Vec<serde::de::IgnoredAny>>,
    }
    // 严格按固定 rustc 增量加载失败前缀匹配，避免 `--cfg` 等回显任意用户输入触发误清
    let starts_with_incremental_io = |text: &str| -> bool {
        let lower = text.trim_start().to_ascii_lowercase();
        lower.starts_with("failed to load dep-graph")
            || lower.starts_with("could not load dep-graph")
            || lower.starts_with("failed to load incremental")
            || lower.starts_with("failed to read incremental")
            || lower.starts_with("failed to create incremental")
            || lower.starts_with("unable to verify incremental")
            || lower.starts_with("corrupted incremental")
    };
    let matches_plain_ice = |text: &str| -> bool {
        let lower = text.trim_start().to_ascii_lowercase();
        lower.starts_with("error: internal compiler error:")
            || lower.starts_with("thread 'rustc' panicked")
            || lower.starts_with("query stack during panic:")
            || lower.starts_with("end of query stack")
            || lower.contains("we would appreciate a bug report")
            || starts_with_incremental_io(text)
    };
    stderr.iter().any(|line| {
        let trimmed = line.trim_start();
        if trimmed.starts_with('{') {
            if let Ok(diag) = serde_json::from_str::<JsonDiag<'_>>(trimmed) {
                // 真实 ICE 的 JSON level 为 "error: internal compiler error"；
                // 普通 "error"（含 compile_error! 与非法 --cfg 回显）绝不按子串误判
                if diag.level.as_deref() == Some("error: internal compiler error") {
                    return true;
                }
                let has_source_span = diag.spans.as_ref().is_some_and(|s| !s.is_empty());
                if !has_source_span
                    && diag.code.is_none()
                    && diag
                        .message
                        .as_deref()
                        .is_some_and(starts_with_incremental_io)
                {
                    return true;
                }
                return false;
            }
        }
        matches_plain_ice(line)
    })
}

impl Started {
    /// Whether the unit was restored from the store, so rustc does not run.
    pub fn restored(&self) -> bool {
        self.replay.is_some()
    }

    /// Whether the unit was already downgraded to metadata-only `Check` inside
    /// [`UnitShare::start`].
    pub fn degraded_to_check(&self) -> bool {
        self.degraded_to_check || self.share.downgraded
    }

    /// Stores the unit after rustc built it successfully. Never fails the
    /// build: a unit that cannot be stored is only compiled again elsewhere.
    /// Input verification runs synchronously right after rustc exits; hashing,
    /// path-binding scans, staging and publishing run on background workers so
    /// downstream crates are not blocked.
    #[tracing::instrument(skip_all)]
    pub fn finish(self, cwd: &Path) {
        if self.restored() || self.degraded_to_check {
            return;
        }
        let session = Arc::clone(&self.share.session);
        let out_dir = self.share.out_dir.clone();
        let outputs = self.share.outputs.clone();
        let deps = self.deps.clone();
        let stdout = self.stdout.take();
        let stderr = self.stderr.take();
        match self.prepare_publish(cwd, stdout, stderr) {
            Ok(Ok(prepared)) => {
                session.spawn_bg(move || prepared.run());
                return;
            }
            Ok(Err(reason)) => {
                session.count(|r| *r.not_published.entry(reason).or_default() += 1);
            }
            Err(e) => {
                debug!("crateshare: cannot store a unit: {e}");
                session.count(|r| *r.not_published.entry("error").or_default() += 1);
            }
        }
        // 不入库的单元也在后台补算产物哈希并记录，不拖慢下游调度
        let provenance = session.built_here();
        let bg_session = Arc::clone(&session);
        session.spawn_bg(move || {
            let outputs = outputs
                .iter()
                .filter_map(|(name, _)| {
                    Some((
                        name.clone(),
                        bg_session.hash(&out_dir.join(name))?.0.to_hex(),
                    ))
                })
                .collect();
            bg_session.record(
                &out_dir,
                UnitRecord {
                    outputs,
                    deps,
                    entry: None,
                    provenance,
                    origin: Origin::Compiled,
                },
            );
        });
    }

    /// Synchronously validates inputs against the pre-compile snapshot and
    /// collects everything the background worker needs to stage, hash, scan
    /// and publish the unit.
    #[tracing::instrument(skip_all)]
    fn prepare_publish(
        self,
        cwd: &Path,
        stdout: Vec<String>,
        stderr: Vec<String>,
    ) -> CargoResult<Result<PreparedPublish, &'static str>> {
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
        // 运行前快照没覆盖到的（第一次见的文件）：改用变更时间核
        let mut unseen = Vec::new();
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
            let covered = self.snapshot.covers(&path);
            match session.hash(&path) {
                Some((key, stat)) if !covered || Some(stat) == self.snapshot.stat(&path) => {
                    if !covered {
                        unseen.push(path);
                    }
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
        // 内容已经在上面读过：核在读之后，读到的就是编译时的
        if let Some(path) = changed_since(&unseen, self.since) {
            debug!(
                "crateshare: {} changed while compiling, or just before",
                path.display()
            );
            return Ok(Err("inputs changed while compiling or just before"));
        }
        if changed {
            return Ok(Err("inputs changed while compiling"));
        }
        if let Some(path) = self.snapshot.changed() {
            debug!("crateshare: {} changed while compiling", path.display());
            return Ok(Err("inputs changed while compiling"));
        }

        // 过程宏的 dylib 也带着自己的路径，但 rustc 按文件路径加载它，不必绑定
        let bound = share
            .names_itself
            .then(|| roots.checkout().to_string_lossy().into_owned());
        let bound_by = share
            .names_itself
            .then(|| "its install name (a dynamic library records its own path)".to_owned());
        let mut env = Vec::new();
        let mut needles: Vec<String> = Vec::new();
        // 每个待查路径来自哪些变量，命中时写进 `bound_by`
        let mut needle_vars: Vec<Vec<String>> = Vec::new();
        for (name, value) in &info.env {
            if bound.is_none() {
                if let Some(v) = value.as_deref() {
                    if roots.normalize(v) != v {
                        match needles.iter().position(|n| n == v) {
                            Some(i) => needle_vars[i].push(name.clone()),
                            None => {
                                needles.push(v.to_owned());
                                needle_vars.push(vec![name.clone()]);
                            }
                        }
                    }
                }
            }
            env.push((name.clone(), value.as_deref().map(|v| roots.normalize(v))));
        }

        let mut output_stats = Vec::with_capacity(share.outputs.len());
        for (name, optional) in &share.outputs {
            let path = share.out_dir.join(name);
            if path.is_dir() {
                // 目录形式的调试信息（.dSYM）这一版不入库
                return Ok(Err("debug info is a directory"));
            }
            match Stat::of(&path) {
                Ok(stat) if stat.kind == Kind::File => {
                    output_stats.push((name.clone(), stat));
                }
                // 调试信息只在开了 debuginfo 时才有
                _ if *optional => {}
                _ => return Ok(Err("an output is missing")),
            }
        }
        // 共享增量的单元只有工作区里的路径变成了相对的：副本里工作区外的目录照原样，
        // 产物里出现就绑定本副本
        if bound.is_none() && self.shared_inc.is_some() {
            if let Some(seed) = &session.seed {
                for name in seed.outside() {
                    if !needles.contains(name) {
                        needles.push(name.clone());
                        needle_vars.push(Vec::new());
                    }
                }
            }
        }
        let dep_info_text = roots.normalize(&paths::read(&dep_info_path)?);
        Ok(Ok(PreparedPublish {
            session: Arc::clone(session),
            out_dir: share.out_dir.clone(),
            dep_info_name: share.dep_info.clone(),
            dep_info_text,
            output_stats,
            pre_key: self.pre_key,
            deps: self.deps,
            inputs,
            env,
            bound,
            bound_by,
            needles,
            needle_vars,
            label: share.label.clone(),
            package: share.package.clone(),
            stdout,
            stderr,
            built_dep_sig: self.share.built_dep_sig,
            _lock: self._lock,
        }))
    }
}

/// Everything needed to stage, hash, scan and publish a compiled unit on a
/// background worker thread.
struct PreparedPublish {
    session: Arc<Session>,
    out_dir: PathBuf,
    dep_info_name: String,
    dep_info_text: String,
    output_stats: Vec<(String, Stat)>,
    pre_key: Key,
    deps: Vec<String>,
    inputs: Vec<Input>,
    env: Vec<(String, Option<String>)>,
    bound: Option<String>,
    /// What bound the unit before its outputs were scanned, see
    /// [`Manifest::bound_by`].
    bound_by: Option<String>,
    needles: Vec<String>,
    /// The variables each of `needles` is the value of.
    needle_vars: Vec<Vec<String>>,
    /// The unit and its package, as [`Session::bound`] takes them.
    label: String,
    package: (String, String),
    stdout: Vec<String>,
    stderr: Vec<String>,
    built_dep_sig: Option<Key>,
    /// Held until publishing completes so concurrent builds waiting on this
    /// unit see the published entry as soon as the lock drops.
    _lock: Option<UnitLock>,
}

impl PreparedPublish {
    fn run(self) {
        let session = Arc::clone(&self.session);
        let out_dir = self.out_dir.clone();
        let deps = self.deps.clone();
        let output_names: Vec<String> = self
            .output_stats
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let reason = match self.publish() {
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
                debug!("crateshare: cannot store a unit: {e}");
                "error"
            }
        };
        session.count(|r| *r.not_published.entry(reason).or_default() += 1);
        let outputs = output_names
            .into_iter()
            .filter_map(|name| {
                let key = session.hash(&out_dir.join(&name))?.0.to_hex();
                Some((name, key))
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

    #[tracing::instrument(skip_all)]
    fn publish(self) -> CargoResult<Result<(UnitRecord, bool), &'static str>> {
        let session = &self.session;
        let roots = &session.roots;
        let staging = session.store.stage()?;
        let mut bound = self.bound;
        let mut bound_by = self.bound_by;
        let finders: Vec<memchr::memmem::Finder<'_>> = self
            .needles
            .iter()
            .map(|n| memchr::memmem::Finder::new(n.as_bytes()))
            .collect();
        let max_needle = self.needles.iter().map(String::len).max().unwrap_or(0);
        let mut stored = Vec::with_capacity(self.output_stats.len() + 1);
        for (name, before_stat) in &self.output_stats {
            let src = self.out_dir.join(name);
            if staging.add_file(name, &src).is_err() {
                staging.discard();
                return Ok(Err("an output is missing"));
            }
            // 拷贝期间目标文件若被外部改动则放弃入库，确保库内字节与编译结果一致
            if Stat::of(&src).ok().as_ref() != Some(before_stat) {
                staging.discard();
                return Ok(Err("output changed while storing"));
            }
            let need_scan = bound.is_none() && max_needle > 0;
            // 不需扫路径且下游已顺手算过哈希并写入索引时，直接零读盘复用
            let key = if !need_scan {
                if let Some(cached) = session.index.read().unwrap().cached(&src, before_stat) {
                    cached
                } else {
                    let staged = staging.file(name);
                    let hashed_at = now_nanos();
                    let (key, _) = hash_file_with(&staged, 0, |_| false)?;
                    session
                        .index
                        .write()
                        .unwrap()
                        .remember(&src, *before_stat, key, hashed_at);
                    key
                }
            } else {
                // 单遍流式读取 staging 文件：同时算 BLAKE3 并扫全部待检路径，命中即短路
                let staged = staging.file(name);
                let hashed_at = now_nanos();
                let mut found = Vec::new();
                let (key, matched) = hash_file_with(&staged, max_needle, |chunk| {
                    found = (0..finders.len())
                        .filter(|&i| finders[i].find(chunk).is_some())
                        .collect();
                    !found.is_empty()
                })?;
                if matched {
                    bound = Some(roots.checkout().to_string_lossy().into_owned());
                    bound_by = Some(held_in_outputs(&found, &self.needle_vars));
                }
                session
                    .index
                    .write()
                    .unwrap()
                    .remember(&src, *before_stat, key, hashed_at);
                key
            };
            stored.push((name.clone(), key.to_hex()));
        }
        let outputs = stored.clone();
        staging.add_bytes(&self.dep_info_name, self.dep_info_text.as_bytes())?;
        stored.push((
            self.dep_info_name.clone(),
            hash_bytes(self.dep_info_text.as_bytes()).to_hex(),
        ));

        let lines = |v: Vec<String>| v.into_iter().map(|l| roots.normalize(&l)).collect();
        let manifest = Manifest {
            format: crateshare_store::FORMAT,
            pre_key: self.pre_key.to_hex(),
            inputs: self.inputs,
            env: self.env,
            bound,
            bound_by,
            files: stored,
            dep_info: Some(self.dep_info_name),
            stdout: lines(self.stdout),
            stderr: lines(self.stderr),
            provenance: session.built_here(),
        };
        let (dir, new) = session.store.publish(staging, &manifest)?;
        if new {
            session.stored(&dir);
        }
        if manifest.bound.is_some() {
            let by = manifest.bound_by.as_deref().unwrap_or(BOUND_BY_UNKNOWN);
            session.bound(&self.label, &self.package, by);
        }
        if let Some(sig) = &self.built_dep_sig
            && manifest.bound.is_none()
            && let Some(rel) = session.store.relative(&dir)
        {
            let _ = session.store.record_built_dep(sig, &rel);
        }
        debug!("crateshare: stored {} (new: {new})", dir.display());
        let record = UnitRecord {
            outputs,
            deps: self.deps,
            entry: Some(dir.to_string_lossy().into_owned()),
            provenance: manifest.provenance,
            origin: Origin::Compiled,
        };
        Ok(Ok((record, new)))
    }
}

/// Whether `dir`, rustc's incremental directory, holds a finished session
/// of a crate named `name`.
fn has_incremental_cache(dir: &Path, name: &str) -> bool {
    let prefix = format!("{name}-");
    let Ok(list) = fs::read_dir(dir) else {
        return false;
    };
    list.flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .filter_map(|e| fs::read_dir(e.path()).ok())
        .flatten()
        .flatten()
        .any(|s| {
            s.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("s-") && !n.ends_with("-working"))
                && s.path().is_dir()
        })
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
    build_dir: &Path,
    honor_off: bool,
) -> CargoResult<Option<(PathBuf, Config)>> {
    let switch = gctx.get_env_os("CRATESHARE");
    if honor_off && switch.as_ref().is_some_and(|v| *v == "0") {
        return Ok(None);
    }
    // Cargo 自己的测试沙箱里默认不共享，测试要共享时设 `CRATESHARE=1`
    if gctx.get_env_os("__CARGO_TEST_ROOT").is_some() && switch.is_none_or(|v| v != "1") {
        return Ok(None);
    }
    let config = gctx
        .get::<Option<Config>>(["crateshare"])?
        .unwrap_or_default();
    if config.enabled == Some(false) {
        return Ok(None);
    }
    let dir = match &config.store {
        Some(dir) => dir.resolve_path(gctx),
        None => match resolve_default_store(
            Some(gctx.home().as_path_unlocked()),
            build_dir,
            git_common_dir(ws_root),
        ) {
            Some(dir) => dir,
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

/// The directories of `checkout` outside the workspace holding the path
/// packages of the build, each the highest one not holding the workspace:
/// `../engine` for `../engine/crates/*`.
fn outside_workspace(bcx: &BuildContext<'_, '_>, checkout: &Path) -> Vec<PathBuf> {
    let ws_root = bcx.ws.root();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for id in bcx.packages.package_ids() {
        let source = id.source_id();
        if !source.is_path() {
            continue;
        }
        let Ok(mut dir) = source.url().to_file_path() else {
            continue;
        };
        if dir.starts_with(ws_root) || !dir.starts_with(checkout) {
            continue;
        }
        while let Some(parent) = dir.parent() {
            if !parent.starts_with(checkout) || ws_root.starts_with(parent) {
                break;
            }
            dir = parent.to_path_buf();
        }
        if !dirs.iter().any(|d| dir.starts_with(d)) {
            dirs.retain(|d| !d.starts_with(&dir));
            dirs.push(dir);
        }
    }
    dirs
}

/// The directory path packages are hashed relative to in their metadata
/// (`-C metadata`, unit directory names). Cargo hashes the path of a
/// package outside the workspace in full, so a sibling repository gets
/// other metadata in every checkout, and so does everything depending on
/// it. With a store configured, the checkout root is used instead; this
/// depends on the configuration only, not on `CRATESHARE=0`, so every
/// command of a checkout agrees.
///
/// Called before cargo checks which units are fresh, so it also makes
/// cargo rebuild the units restored from a store that is gone, see
/// [`forget_stale_restores`]. The root is found by [`checkout_root`], with
/// its exception.
pub fn metadata_root(bcx: &BuildContext<'_, '_>) -> PathBuf {
    let ws_root = bcx.ws.root();
    let build = bcx.ws.build_dir().into_path_unlocked();
    if let Some((ws, cached_build, root)) = &*METADATA_ROOT.lock().unwrap() {
        if ws == ws_root && *cached_build == build {
            return root.clone();
        }
    }
    let store = match configured_store(bcx.gctx, ws_root, &build, false) {
        Ok(Some((dir, _))) if bcx.gctx.cli_unstable().build_dir_new_layout => Some(dir),
        _ => None,
    };
    // 共享关了也查：不再有库可核，从库恢复来的单元都要重来
    forget_stale_restores(bcx, store.as_deref());
    let root = store
        .and_then(|_| checkout_root(bcx))
        .unwrap_or_else(|| ws_root.to_path_buf());
    *METADATA_ROOT.lock().unwrap() = Some((ws_root.to_path_buf(), build, root.clone()));
    root
}

static METADATA_ROOT: Mutex<Option<(PathBuf, PathBuf, PathBuf)>> = Mutex::new(None);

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
/// store that is gone (emptied by `cargo crateshare clear`, of an older format, or
/// no longer configured), so cargo restores them again or compiles them.
/// Units recorded before origins were, that came from a store, are treated
/// alike. Only the units of the profile and targets of this build are
/// looked at: cargo lets builds of others run alongside. A unit whose
/// outputs cannot all be removed keeps its record, to be tried again by the
/// next build, and is used as it is, with a warning.
fn forget_stale_restores(bcx: &BuildContext<'_, '_>, store_dir: Option<&Path>) {
    let build = bcx.ws.build_dir().into_path_unlocked();
    let private = build.join("crateshare");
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
    // 先放回预热挪开的产物，再清旧库恢复来的：放回来的也要一起核对
    recover_warm(&build, &dirs);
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
            debug!("crateshare: forgetting {rel}, restored from a store that is gone");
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
            "crateshare: cannot read all of the restore log `{}`; the units on the lines that \
             cannot be read may not be rebuilt when their store is emptied",
            unread[0]
        ));
    }
    let msg = match kept {
        Ok(kept) if kept.is_empty() => return,
        Ok(kept) => format!(
            "crateshare: cannot remove the outputs of {} units restored from a store that is \
             gone, they are used as they are (first: `{}`)",
            kept.len(),
            kept[0]
        ),
        Err(e) => format!("crateshare: cannot check the units restored from a store: {e}"),
    };
    let _ = bcx.gctx.shell().warn(msg);
}

/// [`metadata_root`] as computed for the build of the workspace at
/// `ws_root`, where the build context is out of reach; computing the
/// metadata of the build's units comes first.
pub fn metadata_root_of(ws_root: &Path) -> PathBuf {
    match &*METADATA_ROOT.lock().unwrap() {
        Some((ws, _, root)) if ws == ws_root => root.clone(),
        _ => ws_root.to_path_buf(),
    }
}

/// Run at the end of `cargo clean`, which only removes this checkout's
/// build directory: says the store was kept, and how to build from scratch.
pub fn note_after_clean(ws: &Workspace<'_>, gctx: &GlobalContext) -> CargoResult<()> {
    let build = ws.build_dir().into_path_unlocked();
    let Ok(Some((dir, _))) = configured_store(gctx, ws.root(), &build, true) else {
        return Ok(());
    };
    if !dir.exists() {
        return Ok(());
    }
    gctx.shell().note(format!(
        "units shared with other checkouts were kept in `{}`; build with `CRATESHARE=0` \
         to compile every unit here, or empty the store with `cargo crateshare clear`",
        dir.display()
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_cmd(inc: &Path) -> ProcessBuilder {
        let mut p = ProcessBuilder::new("rustc");
        p.arg("--crate-name").arg("demo");
        p.arg("-C").arg(format!("incremental={}", inc.display()));
        p
    }

    #[cfg(unix)]
    #[test]
    fn shared_inc_heals_once_after_dep_info_ice_and_skips_rmeta_or_ordinary_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir
            .path()
            .join(format!("store/v{}", crateshare_store::FORMAT));
        let local = dir.path().join("local-inc");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&local).unwrap();
        let shared = crateshare_store::incremental::ensure_shared_dir(
            &store,
            "rustc1",
            Path::new("debug/incremental"),
        )
        .unwrap();
        let crate_dir = shared.join("demo-abc");
        fs::create_dir_all(&crate_dir).unwrap();

        // 1. dep-info 先发出后遇到真实 ICE：必须恰好重试 1 次，且清掉共享坏目录
        let cmd = mk_cmd(&shared);
        let mut calls = 0usize;
        let res = exec_with_shared_incremental(
            &store,
            &local,
            &shared,
            "demo",
            &cmd,
            &mut |_c, _out, err| {
                calls += 1;
                err(r#"{"$message_type":"artifact","artifact":"demo.d","emit":"dep-info"}"#)?;
                if calls == 1 {
                    err("error: internal compiler error: broken dep-graph")?;
                    anyhow::bail!("ice");
                }
                Ok(())
            },
            &mut |_| Ok(()),
            &mut |_| Ok(()),
        );
        assert!(res.is_ok());
        assert_eq!(calls, 2);
        assert!(!crate_dir.exists());

        // 2. .rmeta 已经发出放行下游后才失败：绝不重试，也不删共享缓存
        fs::create_dir_all(&crate_dir).unwrap();
        let mut calls = 0usize;
        let res = exec_with_shared_incremental(
            &store,
            &local,
            &shared,
            "demo",
            &cmd,
            &mut |_c, _out, err| {
                calls += 1;
                err(
                    r#"{"$message_type":"artifact","artifact":"libdemo.rmeta","emit":"metadata"}"#,
                )?;
                err("error: internal compiler error: late")?;
                anyhow::bail!("late ice");
            },
            &mut |_| Ok(()),
            &mut |_| Ok(()),
        );
        assert!(res.is_err());
        assert_eq!(calls, 1);
        assert!(crate_dir.exists());

        // 3. 普通错误（corrupt、compile_error!、非法 --cfg 回显增量关键字）：绝不重试、绝不删缓存
        for diag in [
            r#"{"level":"error","message":"corrupt argument value","rendered":"error: corrupt argument value","spans":[]}"#,
            r#"{"level":"error","message":"internal compiler error","rendered":"error: internal compiler error","spans":[{"file_name":"src/lib.rs"}]}"#,
            r#"{"level":"error","message":"invalid `--cfg` argument: `foo=\"failed to load dep-graph\"`","spans":[]}"#,
        ] {
            let mut calls = 0usize;
            let res = exec_with_shared_incremental(
                &store,
                &local,
                &shared,
                "demo",
                &cmd,
                &mut |_c, _out, err| {
                    calls += 1;
                    err(diag)?;
                    anyhow::bail!("user error");
                },
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            );
            assert!(res.is_err());
            assert_eq!(calls, 1);
            assert!(crate_dir.exists());
        }

        // 4. 并发进程持有共享桶租约时遇 ICE：不删共享目录，自动切到私有增量目录重试 1 次
        let peer_lease =
            crateshare_store::incremental::lock_shared_bucket_shared(&store, &shared).unwrap();
        let mut calls = 0usize;
        let mut retry_used_local = false;
        let res = exec_with_shared_incremental(
            &store,
            &local,
            &shared,
            "demo",
            &cmd,
            &mut |c, _out, err| {
                calls += 1;
                if calls == 1 {
                    err("thread 'rustc' panicked at query")?;
                    anyhow::bail!("ice");
                }
                let expected = format!("incremental={}", local.display());
                retry_used_local = c.get_args().any(|a| a.to_str() == Some(expected.as_str()));
                Ok(())
            },
            &mut |_| Ok(()),
            &mut |_| Ok(()),
        );
        drop(peer_lease);
        assert!(res.is_ok());
        assert_eq!(calls, 2);
        assert!(retry_used_local);
        assert!(crate_dir.exists());
    }

    #[test]
    fn cranelift_flag_compatibility_check() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert!(flags_incompatible_with_cranelift(&s(&[
            "-C",
            "instrument-coverage"
        ])));
        assert!(flags_incompatible_with_cranelift(&s(&[
            "-Cinstrument_coverage"
        ])));
        assert!(flags_incompatible_with_cranelift(&s(&["-Clto=thin"])));
        assert!(flags_incompatible_with_cranelift(&s(&[
            "-Cembed_bitcode=yes"
        ])));
        assert!(flags_incompatible_with_cranelift(&s(&[
            "-Clinker_plugin_lto"
        ])));
        assert!(flags_incompatible_with_cranelift(&s(&[
            "-gCinstrument-coverage"
        ])));
        assert!(flags_incompatible_with_cranelift(&s(&[
            "-gC",
            "instrument_coverage"
        ])));
        assert!(flags_incompatible_with_cranelift(&s(&[
            "-OCembed-bitcode=yes"
        ])));
        assert!(!flags_incompatible_with_cranelift(&s(&[
            "-Cembed-bitcode=no",
            "-Cembed_bitcode=no",
            "-Clto=off",
            "-L/tmp/Cinstrument-coverage"
        ])));
    }

    #[test]
    fn check_fallback_plan_downgrades_build_invocation_and_removes_stale_rlib() {
        let dir = tempfile::tempdir().unwrap();
        let rlib = dir.path().join("libext_sdk-abc.rlib");
        let rmeta = dir.path().join("libext_sdk-abc.rmeta");
        fs::write(&rlib, b"stale-rlib").unwrap();
        fs::write(&rmeta, b"existing-rmeta").unwrap();

        let plan = CheckFallbackPlan {
            non_check_outputs: vec![rlib.clone()],
            own_no_embed_metadata: true,
            nightly: false,
            user_bootstrap: false,
        };
        let mut cmd = ProcessBuilder::new("rustc");
        cmd.args(&[
            "--crate-name",
            "ext_sdk",
            "--emit=dep-info,metadata,link",
            "-Z",
            "embed-metadata=no",
            "-Z",
            "allow-features=",
            "-L",
            "native=/empty",
        ]);
        cmd.env("RUSTC_BOOTSTRAP", "ext_sdk");

        plan.apply(&mut cmd);

        assert!(!rlib.exists(), "stale .rlib must be removed on downgrade");
        assert!(rmeta.exists(), ".rmeta must remain untouched");
        let args: Vec<&str> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.contains(&"--emit=dep-info,metadata"));
        assert!(!args.contains(&"--emit=dep-info,metadata,link"));
        assert!(!args.contains(&"embed-metadata=no"));
        assert!(!args.contains(&"allow-features="));
        assert_eq!(cmd.get_env("RUSTC_BOOTSTRAP"), None);
    }

    #[test]
    fn detach_and_freshen_breaks_hardlink_and_clamps_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let old = FileTime::from_unix_time(1_700_000_000, 0);
        let invocation = FileTime::from_unix_time(1_700_000_100, 0);
        let newer = FileTime::from_unix_time(1_700_000_200, 0);

        // 1. 硬链接 + 过旧 mtime：必须解链并把副本时间夹紧到 invocation，同时不改共享源文件时间
        let shared_old = dir.path().join("shared_old.rmeta");
        let out_old = dir.path().join("out_old.rmeta");
        fs::write(&shared_old, b"old-meta").unwrap();
        filetime::set_file_mtime(&shared_old, old).unwrap();
        fs::hard_link(&shared_old, &out_old).unwrap();

        detach_and_freshen(&out_old, invocation);

        assert_eq!(fs::read(&out_old).unwrap(), b"old-meta");
        assert_eq!(
            FileTime::from_last_modification_time(&fs::symlink_metadata(&out_old).unwrap()),
            invocation
        );
        assert_eq!(
            FileTime::from_last_modification_time(&fs::symlink_metadata(&shared_old).unwrap()),
            old,
            "shared incremental source mtime must not be mutated"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let s_meta = fs::symlink_metadata(&shared_old).unwrap();
            let o_meta = fs::symlink_metadata(&out_old).unwrap();
            assert_eq!(o_meta.nlink(), 1);
            assert_eq!(s_meta.nlink(), 1);
            assert_ne!(o_meta.ino(), s_meta.ino());
        }

        // 2. 硬链接 + 新 mtime（>= invocation）：必须解链，但保留原 mtime 不向前推进
        let shared_new = dir.path().join("shared_new.rmeta");
        let out_new = dir.path().join("out_new.rmeta");
        fs::write(&shared_new, b"new-meta").unwrap();
        filetime::set_file_mtime(&shared_new, newer).unwrap();
        fs::hard_link(&shared_new, &out_new).unwrap();

        detach_and_freshen(&out_new, invocation);

        assert_eq!(
            FileTime::from_last_modification_time(&fs::symlink_metadata(&out_new).unwrap()),
            newer
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let s_meta = fs::symlink_metadata(&shared_new).unwrap();
            let o_meta = fs::symlink_metadata(&out_new).unwrap();
            assert_eq!(o_meta.nlink(), 1);
            assert_ne!(o_meta.ino(), s_meta.ino());
        }

        // 3. 独立文件 + 过旧 mtime：刷新时间到 invocation 且内容完整
        let solo_old = dir.path().join("solo_old.rlib");
        fs::write(&solo_old, b"solo-old").unwrap();
        filetime::set_file_mtime(&solo_old, old).unwrap();
        detach_and_freshen(&solo_old, invocation);
        assert_eq!(fs::read(&solo_old).unwrap(), b"solo-old");
        assert_eq!(
            FileTime::from_last_modification_time(&fs::symlink_metadata(&solo_old).unwrap()),
            invocation
        );

        // 4. 独立文件 + 新 mtime：零拷贝无操作
        let solo_new = dir.path().join("solo_new.rlib");
        fs::write(&solo_new, b"solo-new").unwrap();
        filetime::set_file_mtime(&solo_new, newer).unwrap();
        #[cfg(unix)]
        let before_ino = {
            use std::os::unix::fs::MetadataExt;
            fs::symlink_metadata(&solo_new).unwrap().ino()
        };
        detach_and_freshen(&solo_new, invocation);
        assert_eq!(
            FileTime::from_last_modification_time(&fs::symlink_metadata(&solo_new).unwrap()),
            newer
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::symlink_metadata(&solo_new).unwrap().ino(), before_ino);
        }

        // 5. 目录与缺失路径安全无操作
        let sub = dir.path().join("debug.dSYM");
        fs::create_dir(&sub).unwrap();
        detach_and_freshen(&sub, invocation);
        detach_and_freshen(&dir.path().join("missing.rmeta"), invocation);
    }

    #[cfg(unix)]
    #[test]
    fn artifact_line_detaches_before_unblocking_and_post_exec_rechecks() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let store = dir
            .path()
            .join(format!("store/v{}", crateshare_store::FORMAT));
        let local = dir.path().join("local-inc");
        let ws = dir.path().join("ws");
        let out_dir = ws.join("target/release/build/demo/h/out");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let shared = crateshare_store::incremental::ensure_shared_dir(
            &store,
            "rustc1",
            Path::new("release/incremental"),
        )
        .unwrap();

        let old_session = shared.join("demo-abc/s-old");
        let new_session = shared.join("demo-abc/s-new");
        fs::create_dir_all(&old_session).unwrap();
        fs::create_dir_all(&new_session).unwrap();
        let old_meta = old_session.join("metadata.rmeta");
        fs::write(&old_meta, b"cached-rmeta").unwrap();
        let old_time = FileTime::from_unix_time(1_700_000_000, 0);
        let invocation = FileTime::from_unix_time(1_700_000_500, 0);
        filetime::set_file_mtime(&old_meta, old_time).unwrap();

        let out_rmeta = out_dir.join("libdemo-h.rmeta");
        fs::hard_link(&old_meta, &out_rmeta).unwrap();
        assert_eq!(fs::symlink_metadata(&out_rmeta).unwrap().nlink(), 2);

        let mut cmd = mk_cmd(&shared);
        cmd.cwd(&ws);
        let mut saw_detached_in_downstream = false;
        let res = exec_with_shared_incremental(
            &store,
            &local,
            &shared,
            "demo",
            &cmd,
            &mut |_c, _out, err| {
                // 时机 A：rustc 发出相对 cwd 的 .rmeta 通知
                err(
                    r#"{"$message_type":"artifact","artifact":"target/release/build/demo/h/out/libdemo-h.rmeta","emit":"metadata"}"#,
                )?;
                // 模拟 rustc 退出前增量会话收尾再次把 out/ 里的 .rmeta 硬链接进新会话
                fs::hard_link(&out_rmeta, new_session.join("metadata.rmeta")).unwrap();
                assert_eq!(fs::symlink_metadata(&out_rmeta).unwrap().nlink(), 2);
                Ok(())
            },
            &mut |_| Ok(()),
            &mut |line| {
                detach_from_artifact_line(line, cmd.get_cwd(), invocation);
                if line.contains("libdemo-h.rmeta") {
                    let m = fs::symlink_metadata(&out_rmeta).unwrap();
                    assert_eq!(
                        m.nlink(),
                        1,
                        "must be detached before unblocking downstream"
                    );
                    assert_eq!(FileTime::from_last_modification_time(&m), invocation);
                    saw_detached_in_downstream = true;
                }
                Ok(())
            },
        );
        assert!(res.is_ok());
        assert!(saw_detached_in_downstream);

        // 时机 B：rustc 返回后必须对所有预期输出复查并再次解链
        let outputs = vec![("libdemo-h.rmeta".to_owned(), false)];
        detach_outputs(&out_dir, &outputs, invocation);
        let final_meta = fs::symlink_metadata(&out_rmeta).unwrap();
        let saved_meta = fs::symlink_metadata(new_session.join("metadata.rmeta")).unwrap();
        assert_eq!(final_meta.nlink(), 1);
        assert_ne!(final_meta.ino(), saved_meta.ino());
        assert_eq!(
            FileTime::from_last_modification_time(&final_meta),
            invocation
        );
        assert_eq!(
            FileTime::from_last_modification_time(&fs::symlink_metadata(&old_meta).unwrap()),
            old_time
        );
    }
}
