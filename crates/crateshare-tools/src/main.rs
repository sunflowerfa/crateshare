//! `cargo crateshare`: installs crateshare, and inspects and clears the store of
//! build units it shares between the checkouts of a project.
//!
//! ```text
//! cargo-crateshare install [--from <dir>]   put crateshare in place of the rustup `cargo` proxy
//! cargo crateshare uninstall                put the proxy back
//! cargo crateshare status                   whether it is installed, and the store used here
//! cargo crateshare sources <file>           where the units linked into a program came from
//! cargo crateshare clear [--yes]            empty the store used here
//! cargo crateshare gc [--max <size>]        remove what the checkouts in use do not need
//! cargo crateshare warm <build-dir>         warm the incremental caches of restored units
//! cargo crateshare update [<release>]       install the latest, or a given, signed release
//! ```
//!
//! `status`, `sources` and `clear` take `--store <dir>`, and `sources`
//! takes `--build-dir <dir>`, for when they cannot be found from the
//! current directory.

#![allow(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "a command line tool outside Cargo, printing its results"
)]

mod builds;
mod common;
mod gc;
mod guard;
mod preload;
mod report;
mod sshsig;
mod update;
mod warm;
#[cfg(windows)]
mod winjob;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Layout, exe, is_crateshare_launcher_bytes};
use crateshare_store::{FORMAT, Store, Units, hash_file, load_units};

type Result<T> = std::result::Result<T, String>;

fn main() {
    let mut args: Vec<String> = env::args().skip(1).collect();
    // 作为 `cargo crateshare` 运行时，cargo 把子命令名当第一个参数传进来
    if args.first().map(String::as_str) == Some("crateshare") {
        args.remove(0);
    }
    if let Err(e) = run(args) {
        #[allow(clippy::print_stderr, reason = "reports the error")]
        {
            eprintln!("error: {e}");
        }
        std::process::exit(1);
    }
}

fn run(args: Vec<String>) -> Result<()> {
    let mut opts = Opts::default();
    let mut words = Vec::new();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--from" => opts.from = Some(it.next().ok_or("--from needs a directory")?.into()),
            "--store" => opts.store = Some(it.next().ok_or("--store needs a directory")?.into()),
            "--build-dir" => {
                opts.build_dir = Some(it.next().ok_or("--build-dir needs a directory")?.into())
            }
            "--yes" | "-y" => opts.yes = true,
            "--max" => {
                let s = it.next().ok_or("--max needs a size")?;
                opts.max = Some(gc::parse_max_size(&s).ok_or(format!("not a size: `{s}`"))?);
            }
            "--no-guard" => opts.no_guard = true,
            "--dry-run" | "-n" => opts.dry_run = true,
            "--check" => opts.check = true,
            "--auto" => opts.auto = true,
            "--after-build" => opts.after_build = true,
            "--old-formats" => opts.old_formats = true,
            "-h" | "--help" => words = vec!["help".to_owned()],
            _ => words.push(arg),
        }
    }
    let layout = Layout::new().ok_or("cannot find the Cargo home directory")?;
    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["install"] => install(&layout, opts.from, opts.no_guard),
        ["uninstall"] => uninstall(&layout),
        ["guard-run"] => guard::run_once(&layout),
        ["status"] | [] => status(&layout, &opts),
        ["sources", file] => sources(Path::new(file), &opts),
        ["clear"] => clear(&opts),
        ["gc"] => {
            let (dir, max) = match find_store(&opts)? {
                Found::Store(dir) => (dir, configured_max_size()?),
                Found::Off(why) => return Err(format!("no store here ({why})")),
            };
            gc::gc(
                &dir,
                opts.max
                    .or(max)
                    .unwrap_or(gc::MaxSize::Default)
                    .into_limit(),
                configured_size("max-unused")?,
                opts.dry_run,
                opts.auto,
                opts.after_build,
                opts.old_formats,
                &configured_private()?,
                configured_max_idle()?,
            )
        }
        ["preload", file] => preload::preload(Path::new(file)),
        ["warm", build] => warm::warm(Path::new(build), None),
        ["warm", build, store] => warm::warm(Path::new(build), Some(Path::new(store))),
        ["update"] => update::update(&layout, None, opts.check, opts.auto),
        ["update", release] => update::update(&layout, Some(release), opts.check, opts.auto),
        ["why"] => report::why(opts.build_dir.as_deref()),
        ["usage"] => match find_store(&opts)? {
            Found::Store(dir) => report::usage(&dir, configured_max_idle()?),
            Found::Off(why) => Err(format!("no store here ({why})")),
        },
        _ => {
            println!("{}", HELP);
            Ok(())
        }
    }
}

const HELP: &str = "\
usage: cargo crateshare <command>

  install [--from <dir>] [--no-guard]
                          put crateshare in place of the rustup `cargo` proxy
                          (and install an OS guard against `rustup self update`)
  uninstall               remove the guard and put the rustup proxy back
  status                  whether crateshare is installed, and the store used here
  why                     what the last build here compiled rather than restored,
                          and why (the file or dependency that changed)
  usage                   the size of the store and of each checkout using it
  sources <file>          where the units linked into a program came from
  clear [--yes]           empty the store used here
  gc [--max <size|none>]  remove the entries the checkouts in use do not need,
                          down to the limit (`crateshare.max-size`, default 50GB);
                          -n to see; --old-formats removes stores of older formats
  preload <library>       load a procedural macro a build restored, so that macOS
                          checks it now rather than in the next compile (Cargo
                          runs it as it restores one)
  warm <build-dir>        compile again the units a build there restored, for
                          their incremental caches (Cargo runs it after such
                          a build; `crateshare.warm-incremental = false` stops it)
  update [<release>]      install the latest release, or the one named, once its
                          signature is checked; --check only tells. A release
                          checks once a day by itself (`crateshare.update` in
                          $CARGO_HOME/config.toml: false, or a release to keep)

  --store <dir>           the store, when not found from the current directory
  --build-dir <dir>       for `sources` and `why`, the build directory

Set CRATESHARE=0 to build without the store, CRATESHARE=stock to run the
toolchain's own Cargo.";

#[derive(Default)]
struct Opts {
    from: Option<PathBuf>,
    store: Option<PathBuf>,
    build_dir: Option<PathBuf>,
    yes: bool,
    max: Option<gc::MaxSize>,
    dry_run: bool,
    check: bool,
    auto: bool,
    /// `gc` started by a build that stopped using entries.
    after_build: bool,
    old_formats: bool,
    no_guard: bool,
}

/// The programs a release of crateshare consists of.
const PROGRAMS: [&str; 3] = ["cargo", "cargo-crateshare", "crateshare-launcher"];

fn install(layout: &Layout, from: Option<PathBuf>, no_guard: bool) -> Result<()> {
    let from = match from {
        Some(dir) => dir,
        None => env::current_exe()
            .map_err(|e| e.to_string())?
            .parent()
            .ok_or("cannot find the directory of this program")?
            .to_path_buf(),
    };
    for name in PROGRAMS {
        let path = from.join(exe(name));
        if !path.is_file() {
            return Err(format!("`{}` is missing", path.display()));
        }
    }
    // 先取外层 lifecycle.lock 串行化并发 install/uninstall，再取 guard.lock 与 guard-run
    // 互斥（严格遵守 lifecycle.lock -> guard.lock 顺序，避免卸载停服时与 guard-run 死锁）
    let _lifecycle_lock = guard::lock_lifecycle(layout)
        .map_err(|e| format!("cannot lock lifecycle during install: {e}"))?;
    let _guard_lock = guard::lock_exclusive(layout)
        .map_err(|e| format!("cannot lock guard during install: {e}"))?;
    let cargo = layout.cargo();
    let launcher = from.join(exe("crateshare-launcher"));
    let proxy = layout.proxy();
    // 与 guard-run 共用同一套 rustup 代理身份核验：仅当 bin/cargo 确认为真实 rustup
    // 代理时才备份，绝不在中断重装场景下把不含新标记的旧 launcher 覆盖写进代理备份
    if guard::is_verified_rustup_proxy(&layout.bin, &cargo) {
        // ~/.cargo/bin/cargo 是 rustup 本体的硬链接：只能改名挪走，原地写会把 rustup 一起改掉
        mkdir(proxy.parent().unwrap())?;
        keep_proxy(&cargo, &proxy)?;
        println!("kept the rustup proxy as {}", proxy.display());
    } else if !proxy.exists() {
        return Err(format!(
            "`{}` is not a verified rustup proxy and no proxy was kept before; install rustup first",
            cargo.display()
        ));
    }
    for name in PROGRAMS {
        place(&from.join(exe(name)), &layout.installed(name))?;
    }
    place(&launcher, &cargo)?;
    place(
        &from.join(exe("cargo-crateshare")),
        &layout.bin.join(exe("cargo-crateshare")),
    )?;
    println!("installed crateshare: {} now runs it", cargo.display());
    warn_shadowed(layout);

    // rustup 自更新会把代理放回去；不让它自动更新，被换回时 `cargo crateshare status` 能看出来
    let rustup = layout.bin.join(exe("rustup"));
    let off = Command::new(&rustup)
        .args(["set", "auto-self-update", "disable"])
        .status()
        .is_ok_and(|s| s.success());
    if off {
        println!(
            "turned off rustup's automatic self-update (`rustup set auto-self-update enable` to turn it on)"
        );
    } else {
        println!(
            "could not turn off rustup's automatic self-update; a rustup update may put the proxy back"
        );
    }
    match guard::install(layout, no_guard) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        guard::GuardOutcome::Installed(path) => {
            println!(
                "guard installed: {} restores crateshare if rustup replaces it",
                path.display()
            );
        }
        guard::GuardOutcome::Skipped(_) => {}
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        guard::GuardOutcome::Unavailable(why) => {
            println!(
                "guard not installed ({why}); rerun `cargo-crateshare install` after `rustup self update`"
            );
        }
    }
    drop(_guard_lock);
    drop(_lifecycle_lock);
    Ok(())
}

/// Moves the rustup proxy `cargo` to `proxy`. A symbolic link (as some
/// rustup installs make, relative to `bin/`) is made again pointing to the
/// same file by its absolute path, since moving it would break it.
fn keep_proxy(cargo: &Path, proxy: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(cargo).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(cargo).map_err(|e| e.to_string())?;
        let target = match cargo.parent() {
            Some(dir) if target.is_relative() => dir.join(target),
            _ => target,
        };
        let _ = fs::remove_file(proxy);
        symlink(&target, proxy)
            .and_then(|()| fs::remove_file(cargo))
            .map_err(|e| format!("cannot move the rustup proxy: {e}"))
    } else {
        fs::rename(cargo, proxy).map_err(|e| format!("cannot move the rustup proxy: {e}"))
    }
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

fn uninstall(layout: &Layout) -> Result<()> {
    // 全程持有 lifecycle.lock + guard.lock 直到代理还原、程序删除与空子目录清理全部结束，
    // 绝不在释锁后删目录以免并发 install 移走代理后写私有 bin 失败；取锁失败直接报错
    let guard_locks = guard::remove_and_lock(layout)
        .map_err(|e| format!("cannot lock guard during uninstall: {e}"))?;
    let cargo = layout.cargo();
    let proxy = layout.proxy();
    if proxy.exists() {
        fs::rename(&proxy, &cargo).map_err(|e| format!("cannot put the rustup proxy back: {e}"))?;
    } else if is_launcher(layout, &cargo)
        || fs::read(&cargo).is_ok_and(|bytes| is_crateshare_launcher_bytes(&bytes))
    {
        // 没留下代理：rustup 的代理就是 rustup 本体的硬链接，照样建一个
        let rustup = layout.bin.join(exe("rustup"));
        let tmp = cargo.with_extension("crateshare-tmp");
        let _ = fs::remove_file(&tmp);
        fs::hard_link(&rustup, &tmp)
            .and_then(|()| fs::rename(&tmp, &cargo))
            .map_err(|e| format!("cannot link `{}` as cargo: {e}", rustup.display()))?;
    }
    let tool = layout.bin.join(exe("cargo-crateshare"));
    if same_content(&tool, &layout.installed("cargo-crateshare")) {
        remove(&tool)?;
    }
    for name in PROGRAMS {
        remove(&layout.installed(name))?;
    }
    remove(&layout.dir.join("toolchains.txt"))?;
    for dir in [layout.dir.join("bin"), layout.dir.join("rustup-proxy")] {
        let _ = fs::remove_dir(dir);
    }
    // 保留稳定锁文件 lifecycle.lock / guard.lock 不 unlink，目录清理完后再按逆序释锁
    drop(guard_locks);
    println!(
        "uninstalled crateshare: {} is the rustup proxy again",
        cargo.display()
    );
    println!(
        "stores of built units are kept; `cargo crateshare clear` before uninstalling empties one"
    );
    println!("`rustup set auto-self-update enable` turns rustup's automatic self-update back on");
    Ok(())
}

fn status(layout: &Layout, opts: &Opts) -> Result<()> {
    println!(
        "crateshare {}",
        update::RELEASE.unwrap_or("built from source")
    );
    let cargo = layout.cargo();
    if is_launcher(layout, &cargo) {
        println!("installed: {} runs crateshare", cargo.display());
    } else if layout.installed("cargo").exists() {
        println!(
            "replaced: {} no longer runs crateshare (a rustup update may have put its proxy back); \
             run `{}` again",
            cargo.display(),
            layout.installed("cargo-crateshare").display()
        );
    } else {
        println!("not installed");
    }
    if is_launcher(layout, &cargo) {
        warn_shadowed(layout);
    }
    match guard::status(layout) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        guard::GuardStatus::Active(path) => println!("guard: active ({})", path.display()),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        guard::GuardStatus::Inactive => println!("guard: not installed"),
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        guard::GuardStatus::Unsupported => {}
    }
    match find_store(opts)? {
        Found::Store(dir) => {
            // 只看已有的库，不新建
            match Store::open_existing(&dir) {
                Ok(Some(store)) => println!("store: {} ({})", dir.display(), measure(&store)),
                Ok(None) => println!("store: {} (empty)", dir.display()),
                Err(e) => println!("store: {} (cannot be read: {e})", dir.display()),
            }
        }
        Found::Off(why) => println!("store: none here ({why})"),
    }
    Ok(())
}

enum Found {
    Store(PathBuf),
    Off(String),
}

/// Picks the Cargo config file inside `dir`, matching Cargo's
/// `GlobalContext::get_file_path`: extensionless `config` takes precedence
/// over `config.toml`, and `config.toml` is never loaded alongside it.
fn pick_config_file(dir: &Path) -> Option<PathBuf> {
    let legacy = dir.join("config");
    if legacy.exists() {
        return Some(legacy);
    }
    let toml = dir.join("config.toml");
    if toml.exists() {
        return Some(toml);
    }
    None
}

/// The loaded Cargo configuration files applying to `cwd`, nearest first,
/// each paired with the directory its relative paths are resolved from.
/// Matches Cargo's `GlobalContext::walk_tree` (`config` exclusively preferred
/// over `config.toml` per directory, deduplicating canonical directories).
fn config_tables(cwd: &Path, cargo_home: Option<&Path>) -> Result<Vec<(PathBuf, toml::Table)>> {
    let mut seen = BTreeSet::new();
    let mut configs: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in cwd.ancestors() {
        let config_root = dir.join(".cargo");
        if let Some(file) = pick_config_file(&config_root) {
            configs.push((file, dir.to_path_buf()));
        }
        let canonical = fs::canonicalize(&config_root).unwrap_or(config_root);
        seen.insert(canonical);
    }
    if let Some(home) = cargo_home {
        let canonical_home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        if !seen.contains(&canonical_home) && !seen.contains(home) {
            if let Some(file) = pick_config_file(home) {
                let base = home.parent().map(Path::to_path_buf).unwrap_or_default();
                configs.push((file, base));
            }
        }
    }
    let mut out = Vec::new();
    for (file, base) in configs {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let table: toml::Table = text
            .parse()
            .map_err(|e| format!("cannot read `{}`: {e}", file.display()))?;
        out.push((base, table));
    }
    Ok(out)
}

#[derive(serde::Deserialize)]
struct CargoMetadataDirs {
    workspace_root: PathBuf,
    target_directory: PathBuf,
    #[serde(default)]
    build_directory: Option<PathBuf>,
}

enum CargoMetaError {
    NotAvailable,
    Failed(String),
}

/// Queries Cargo itself (`cargo metadata --no-deps --format-version 1`) so
/// workspace discovery, `.cargo/config` vs `.cargo/config.toml` precedence,
/// `include`, `build.build-dir` templates, and env vars match Cargo verbatim.
fn cargo_metadata_dirs(
    cwd: &Path,
    cargo_bin: Option<&Path>,
) -> std::result::Result<Option<CargoMetadataDirs>, CargoMetaError> {
    let Some(cargo) = cargo_bin else {
        return Err(CargoMetaError::NotAvailable);
    };
    let out = Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(cwd)
        .env("CRATESHARE", "stock")
        .output()
        .map_err(|_| CargoMetaError::NotAvailable)?;
    if out.status.success() {
        serde_json::from_slice::<CargoMetadataDirs>(&out.stdout)
            .map(Some)
            .map_err(|e| CargoMetaError::Failed(format!("invalid `cargo metadata` JSON: {e}")))
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("could not find `Cargo.toml`") {
            Ok(None)
        } else {
            Err(CargoMetaError::Failed(stderr.trim().to_owned()))
        }
    }
}

fn has_config_include(tables: &[(PathBuf, toml::Table)]) -> bool {
    tables.iter().any(|(_, t)| t.contains_key("include"))
}

/// The `[crateshare]` tables of the configuration files that apply here,
/// nearest first, with the directory each is relative to.
fn sections() -> Result<Vec<(PathBuf, toml::Table)>> {
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let home = home::cargo_home().ok();
    let mut out = Vec::new();
    for (base, mut table) in config_tables(&cwd, home.as_deref())? {
        if let Some(toml::Value::Table(section)) = table.remove("crateshare") {
            out.push((base, section));
        }
    }
    Ok(out)
}

/// Resolves the authoritative workspace root for `cwd`:
/// 1. First asks Cargo itself (`cargo locate-project --workspace`) so nested
///    workspaces, `workspace.exclude`, and `package.workspace` match Cargo
///    verbatim.
/// 2. Falls back to static manifest inspection only when no Cargo binary is
///    reachable; if an outer `[workspace]` might exclude an inner package and
///    cannot be decided statically, returns an error asking for `--store` or
///    `--build-dir` rather than guessing the wrong volume.
fn workspace_root_from(cwd: &Path, cargo_bin: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(cargo) = cargo_bin
        && let Ok(out) = Command::new(cargo)
            .args(["locate-project", "--workspace", "--message-format=plain"])
            .current_dir(cwd)
            .env("CRATESHARE", "stock")
            .output()
    {
        if out.status.success() {
            let manifest = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            if let Some(root) = manifest.parent() {
                return Ok(Some(root.to_path_buf()));
            }
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("could not find `Cargo.toml`") {
                return Ok(None);
            }
        }
    }
    workspace_root_from_fs(cwd)
}

/// Static fallback for workspace root discovery matching `Workspace::find_root`:
/// stops at the nearest `[workspace]` (never climbing into an outer workspace),
/// honors explicit `package.workspace`, and errors instead of guessing when an
/// outer `[workspace]` may exclude an inner package.
fn workspace_root_from_fs(cwd: &Path) -> Result<Option<PathBuf>> {
    let mut nearest_pkg: Option<(PathBuf, toml::Table)> = None;
    for dir in cwd.ancestors() {
        let manifest = dir.join("Cargo.toml");
        let Ok(text) = fs::read_to_string(&manifest) else {
            continue;
        };
        let table: toml::Table = text
            .parse()
            .map_err(|e| format!("cannot read `{}`: {e}", manifest.display()))?;
        if nearest_pkg.is_none() {
            // 最近的 Cargo.toml 本身带 [workspace]：就是当前工作区根，绝不继续往上找外层
            if table.contains_key("workspace") {
                return Ok(Some(dir.to_path_buf()));
            }
            if let Some(rel) = table
                .get("package")
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
            {
                let ws = dir.join(rel);
                return Ok(Some(fs::canonicalize(&ws).unwrap_or(ws)));
            }
            nearest_pkg = Some((dir.to_path_buf(), table));
            continue;
        }
        // 已找到内层单包后，若上层存在 [workspace]，无 Cargo 可权威解析成员/exclude 时
        // 拒绝盲猜，要求显式 --store 或 --build-dir，杜绝跨卷误清
        if table.contains_key("workspace") {
            return Err(format!(
                "cannot determine whether `{}` belongs to outer workspace `{}` without `cargo`; \
                 pass `--store` or `--build-dir`",
                nearest_pkg.unwrap().0.display(),
                dir.display()
            ));
        }
    }
    Ok(nearest_pkg.map(|(dir, _)| dir))
}

/// Computes Cargo's `{workspace-path-hash}` segment verbatim
/// (`StableSipHasher128` over `canonicalize(workspace_manifest_path)`, split
/// `xx/yyyyyyyyyyyyyy`), matching `GlobalContext::custom_build_dir`.
fn workspace_path_hash(workspace_root: &Path) -> String {
    let manifest = workspace_root.join("Cargo.toml");
    let real_path = fs::canonicalize(&manifest).unwrap_or(manifest);
    let mut hasher = rustc_stable_hash::StableSipHasher128::new();
    real_path.hash(&mut hasher);
    let num: u64 = Hasher::finish(&hasher);
    let mut hex = String::with_capacity(16);
    for b in num.to_le_bytes() {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("{}{}{}", &hex[0..2], std::path::MAIN_SEPARATOR, &hex[2..])
}

/// Expands Cargo's `build.build-dir` template variables so volume detection
/// matches Cargo's own `GlobalContext::custom_build_dir`. Rejects unknown
/// `{...}` variables rather than guessing the wrong volume.
fn expand_build_dir_template(
    raw: &str,
    base: &Path,
    workspace_root: &Path,
    cargo_home: Option<&Path>,
) -> Result<PathBuf> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            return Err(format!(
                "invalid `build.build-dir` template `{raw}`; pass `--store` or `--build-dir`"
            ));
        };
        let var = &after[..close];
        match var {
            "workspace-root" => out.push_str(&workspace_root.to_string_lossy()),
            "cargo-cache-home" => {
                let Some(home) = cargo_home else {
                    return Err(format!(
                        "cannot expand `{{cargo-cache-home}}` in `{raw}`; pass `--store` or `--build-dir`"
                    ));
                };
                out.push_str(&home.to_string_lossy());
            }
            "workspace-path-hash" => out.push_str(&workspace_path_hash(workspace_root)),
            other => {
                return Err(format!(
                    "unexpected template variable `{{{other}}}` in `build.build-dir` (`{raw}`); \
                     pass `--store` or `--build-dir`"
                ));
            }
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    let path = PathBuf::from(out);
    Ok(if path.is_absolute() {
        path
    } else {
        base.join(path)
    })
}

/// Resolves the effective build directory the way Cargo does:
/// `--build-dir` > `CARGO_BUILD_BUILD_DIR` > `[build] build-dir` >
/// `CARGO_TARGET_DIR` / `CARGO_BUILD_TARGET_DIR` > `[build] target-dir` >
/// `<workspace_root>/target` (preserving symlinked default `target/` volume
/// detection) > `cwd`.
fn resolve_build_dir(
    explicit: Option<&Path>,
    cwd: &Path,
    cargo_home: Option<&Path>,
    cargo_bin: Option<&Path>,
    env_build_dir: Option<&str>,
    env_target_dir: Option<&str>,
    tables: &[(PathBuf, toml::Table)],
) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            cwd.join(dir)
        });
    }
    let found_ws = workspace_root_from(cwd, cargo_bin)?;
    let ws_root = found_ws.as_deref().unwrap_or(cwd);
    if let Some(raw) = env_build_dir.filter(|s| !s.is_empty()) {
        return expand_build_dir_template(raw, cwd, ws_root, cargo_home);
    }
    for (base, table) in tables {
        if let Some(raw) = table
            .get("build")
            .and_then(|b| b.get("build-dir"))
            .and_then(|v| v.as_str())
        {
            return expand_build_dir_template(raw, base, ws_root, cargo_home);
        }
    }
    if let Some(raw) = env_target_dir.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        return Ok(if p.is_absolute() { p } else { cwd.join(p) });
    }
    for (base, table) in tables {
        if let Some(raw) = table
            .get("build")
            .and_then(|b| b.get("target-dir"))
            .and_then(|v| v.as_str())
        {
            let p = PathBuf::from(raw);
            return Ok(if p.is_absolute() { p } else { base.join(p) });
        }
    }
    // 无自定义配置时，与 Workspace::default_target_dir 一致使用 `<workspace_root>/target`，
    // 使指向外卷的默认 `target` 软链接能被 same_volume 准确识别
    Ok(match found_ws {
        Some(root) => root.join("target"),
        None => cwd.to_path_buf(),
    })
}

/// `crateshare.max-size`, accepting `"none"` / `"unlimited"`, `"auto"` /
/// `"default"`, or a byte size.
fn configured_max_size() -> Result<Option<gc::MaxSize>> {
    for (_, section) in sections()? {
        if let Some(v) = section.get("max-size").and_then(|v| v.as_str()) {
            return gc::parse_max_size(v)
                .map(Some)
                .ok_or(format!("`crateshare.max-size` is not a size: `{v}`"));
        }
    }
    Ok(None)
}

/// A size set in `crateshare.<key>`: `max-unused`, what the entries no build
/// directory uses may take.
fn configured_size(key: &str) -> Result<Option<u64>> {
    for (_, section) in sections()? {
        if let Some(v) = section.get(key).and_then(|v| v.as_str()) {
            return gc::parse_size(v)
                .map(Some)
                .ok_or(format!("`crateshare.{key}` is not a size: `{v}`"));
        }
    }
    Ok(None)
}

/// `crateshare.max-idle`: how long a build directory may go without building
/// before `gc` empties it of what Cargo built; `None` when turned off.
fn configured_max_idle() -> Result<Option<u64>> {
    for (_, section) in sections()? {
        if let Some(v) = section.get("max-idle").and_then(|v| v.as_str()) {
            return gc::parse_duration(v)
                .ok_or(format!("`crateshare.max-idle` is not a time: `{v}`"));
        }
    }
    Ok(Some(gc::DEFAULT_MAX_IDLE))
}

/// `crateshare.private-profiles`, `["dist"]` by default.
fn configured_private() -> Result<Vec<String>> {
    for (_, section) in sections()? {
        if let Some(list) = section.get("private-profiles").and_then(|v| v.as_array()) {
            return Ok(list
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect());
        }
    }
    Ok(vec!["dist".to_owned()])
}

/// The store a build in the current directory uses, found the way Cargo
/// finds it: `[crateshare] store` in the nearest `.cargo/config` / `config.toml`,
/// else `$CARGO_HOME/crateshare/store` when on the same volume, else the
/// workspace root's common git directory.
fn find_store(opts: &Opts) -> Result<Found> {
    if let Some(dir) = &opts.store {
        return Ok(Found::Store(dir.clone()));
    }
    if env::var_os("CRATESHARE").is_some_and(|v| v == "0") {
        return Ok(Found::Off("CRATESHARE=0".into()));
    }
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let cargo_home = home::cargo_home().ok();
    let env_enabled = env::var("CARGO_CRATESHARE_ENABLED").ok();
    let env_store = env::var("CARGO_CRATESHARE_STORE").ok();
    let env_build_dir = env::var("CARGO_BUILD_BUILD_DIR").ok();
    let env_target_dir = env::var("CARGO_TARGET_DIR")
        .or_else(|_| env::var("CARGO_BUILD_TARGET_DIR"))
        .ok();
    let cargo_bin = env::var_os("CARGO")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            Layout::new()
                .map(|l| l.installed("cargo"))
                .filter(|p| p.is_file())
        })
        .or_else(|| Some(PathBuf::from(exe("cargo"))));
    find_store_in(
        opts.build_dir.as_deref(),
        &cwd,
        cargo_home.as_deref(),
        cargo_bin.as_deref(),
        env_enabled.as_deref(),
        env_store.as_deref(),
        env_build_dir.as_deref(),
        env_target_dir.as_deref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn find_store_in(
    explicit_build_dir: Option<&Path>,
    cwd: &Path,
    cargo_home: Option<&Path>,
    cargo_bin: Option<&Path>,
    env_enabled: Option<&str>,
    env_store: Option<&str>,
    env_build_dir: Option<&str>,
    env_target_dir: Option<&str>,
) -> Result<Found> {
    if env_enabled == Some("false") {
        return Ok(Found::Off("CARGO_CRATESHARE_ENABLED=false".into()));
    }
    let tables = config_tables(cwd, cargo_home)?;
    // 在读取任何配置文件里的 [crateshare] 之前先检查 include：即使 $CARGO_HOME 配了 store A，
    // 项目 .cargo/config.toml 的 include 也可能将其覆盖为 store B 或关闭共享；此时 --build-dir
    // 无法替代 --store
    if has_config_include(&tables) {
        return Err(
            "Cargo config uses `include`, which may override `[crateshare]` or `build.build-dir`; \
             pass `--store` explicitly (`--build-dir` cannot substitute for `--store`)"
                .into(),
        );
    }
    let mut enabled = match env_enabled {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let mut store = env_store.filter(|s| !s.is_empty()).map(|s| {
        let p = PathBuf::from(s);
        if p.is_absolute() { p } else { cwd.join(p) }
    });
    for (base, table) in &tables {
        let Some(section) = table.get("crateshare").and_then(|v| v.as_table()) else {
            continue;
        };
        if enabled.is_none() {
            enabled = section.get("enabled").and_then(|v| v.as_bool());
        }
        if store.is_none() {
            store = section
                .get("store")
                .and_then(|v| v.as_str())
                .map(|s| base.join(s));
        }
    }
    if enabled == Some(false) {
        return Ok(Found::Off("crateshare.enabled = false".into()));
    }
    if let Some(dir) = store {
        return Ok(Found::Store(dir));
    }
    // 同时解析参考 build-dir 与权威 workspace_root，确保外置卷回退与构建侧一样从
    // workspace_root 解析公共 Git 目录（子模块成员也能定位到所属工作区仓库的 .git）
    let (reference, ws_root) = match cargo_metadata_dirs(cwd, cargo_bin) {
        Ok(Some(meta)) => {
            let reference = if let Some(dir) = explicit_build_dir {
                dir.to_path_buf()
            } else if let Some(build_dir) = meta.build_directory {
                build_dir
            } else if let Some(raw) = env_build_dir.filter(|s| !s.is_empty()) {
                expand_build_dir_template(raw, cwd, &meta.workspace_root, cargo_home)?
            } else if let Some((base, raw)) = tables.iter().find_map(|(base, t)| {
                t.get("build")
                    .and_then(|b| b.get("build-dir"))
                    .and_then(|v| v.as_str())
                    .map(|raw| (base, raw))
            }) {
                expand_build_dir_template(raw, base, &meta.workspace_root, cargo_home)?
            } else {
                meta.target_directory
            };
            (reference, meta.workspace_root)
        }
        Ok(None) => {
            let reference = resolve_build_dir(
                explicit_build_dir,
                cwd,
                cargo_home,
                None,
                env_build_dir,
                env_target_dir,
                &tables,
            )?;
            (reference, cwd.to_path_buf())
        }
        Err(CargoMetaError::Failed(msg)) => {
            if let Some(dir) = explicit_build_dir {
                if let Some(home) = cargo_home
                    && crateshare_store::same_volume(
                        &crateshare_store::default_global_store(home),
                        dir,
                    )
                {
                    (dir.to_path_buf(), cwd.to_path_buf())
                } else {
                    return Err(format!(
                        "cannot determine workspace root via `cargo metadata` ({msg}) for \
                         external-volume git fallback; pass `--store`"
                    ));
                }
            } else {
                return Err(format!(
                    "cannot determine Cargo build directory via `cargo metadata` ({msg}); \
                     pass `--store` or `--build-dir`"
                ));
            }
        }
        Err(CargoMetaError::NotAvailable) => {
            let ws_root = workspace_root_from(cwd, None)?.unwrap_or_else(|| cwd.to_path_buf());
            let reference = resolve_build_dir(
                explicit_build_dir,
                cwd,
                cargo_home,
                None,
                env_build_dir,
                env_target_dir,
                &tables,
            )?;
            (reference, ws_root)
        }
    };
    let git = crateshare_store::git_common_dir(&ws_root);
    match crateshare_store::resolve_default_store(cargo_home, &reference, git) {
        Some(dir) => Ok(Found::Store(dir)),
        None => Ok(Found::Off(
            "CARGO_HOME and git common dir are not on the same volume as the build directory, \
             and no `[crateshare] store` is configured; pass `--store`"
                .into(),
        )),
    }
}

/// Lists the units linked into `file`: the unit that produced it and,
/// through the artifacts each unit was built from, all the units below it.
fn sources(file: &Path, opts: &Opts) -> Result<()> {
    let build_dir = match &opts.build_dir {
        Some(dir) => dir.clone(),
        None => file
            .canonicalize()
            .map_err(|e| format!("cannot read `{}`: {e}", file.display()))?
            .ancestors()
            .find(|d| d.join("crateshare").join("units.json").is_file())
            .ok_or("no unit records above this file; pass --build-dir")?
            .to_path_buf(),
    };
    let units: Units = load_units(&build_dir.join("crateshare").join("units.json"));
    let mut by_hash = BTreeMap::new();
    for (dir, record) in &units {
        for (_, hash) in &record.outputs {
            by_hash.insert(hash.as_str(), (dir, record));
        }
    }
    let top = hash_file(file)
        .map_err(|e| format!("cannot read `{}`: {e}", file.display()))?
        .to_hex();
    let mut todo = vec![top];
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    let mut unknown = 0;
    while let Some(hash) = todo.pop() {
        if !seen.insert(hash.clone()) {
            continue;
        }
        match by_hash.get(hash.as_str()) {
            Some((dir, record)) => {
                if found.iter().any(|(d, _)| d == dir) {
                    continue;
                }
                found.push((*dir, *record));
                todo.extend(record.deps.iter().cloned());
            }
            None => unknown += 1,
        }
    }
    if found.is_empty() {
        return Err(format!(
            "`{}` was not built by crateshare in `{}`",
            file.display(),
            build_dir.display()
        ));
    }
    found.sort_by(|a, b| a.0.cmp(b.0));
    let here = build_dir.to_string_lossy().into_owned();
    let mut checkouts = BTreeSet::new();
    let mut from_store = 0;
    for (dir, record) in &found {
        let p = &record.provenance;
        let commit = p.commit.as_deref().map_or("-", |c| &c[..c.len().min(10)]);
        let origin = if record.entry.is_some() {
            "store"
        } else {
            "here"
        };
        if record.entry.is_some() {
            from_store += 1;
        }
        checkouts.insert(p.checkout.as_str());
        println!(
            "{dir:<48} {origin:<5} {} @ {commit} {}",
            p.checkout,
            date(p.built_at)
        );
    }
    println!(
        "{} units: {from_store} shared through the store, {} built only in {here}; \
         built in {} checkouts; {unknown} artifacts without a record",
        found.len(),
        found.len() - from_store,
        checkouts.len()
    );
    Ok(())
}

/// Empties the store, without disturbing builds using it: the store's
/// directory is renamed away first, so a build sees either every entry or
/// none, and one that was cloning from it compiles the unit instead.
fn clear(opts: &Opts) -> Result<()> {
    let dir = match find_store(opts)? {
        Found::Store(dir) => dir,
        Found::Off(why) => return Err(format!("no store here ({why})")),
    };
    let current = dir.join(format!("v{FORMAT}"));
    if !current.exists() {
        println!("{} is empty", dir.display());
        return Ok(());
    }
    // 读不出来的库也能清空：只是说不出里面有多少
    let held = match Store::open_existing(&dir) {
        Ok(Some(store)) => measure(&store).to_string(),
        _ => "a store that cannot be read".to_owned(),
    };
    if !opts.yes {
        println!(
            "{} holds {held}; run with --yes to remove them",
            dir.display()
        );
        return Ok(());
    }
    // 无条件在 v<FORMAT> 之外的稳定根锁上取独占锁，避免与首次建桶或正在运行中的共享增量构建撞车
    let _shared_root_lock =
        match crateshare_store::incremental::try_lock_shared_root_exclusive(&dir) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                return Err(format!(
                    "cannot clear `{}`: a build or warm process is currently using shared \
                     incremental caches; try again once builds finish",
                    dir.display()
                ));
            }
            Err(e) => {
                return Err(format!(
                    "cannot lock shared incremental root of `{}`: {e}",
                    dir.display()
                ));
            }
        };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let doomed = dir.join(format!("v{FORMAT}.cleared-{}-{stamp}", std::process::id()));
    fs::rename(&current, &doomed).map_err(|e| format!("cannot clear `{}`: {e}", dir.display()))?;
    drop(_shared_root_lock);
    remove_tree(&doomed).map_err(|e| format!("cannot remove `{}`: {e}", doomed.display()))?;
    println!("removed {held} from {}", dir.display());
    Ok(())
}

/// What a store holds. Restored copies share blocks with the entries on file
/// systems that clone, so this is more than the disk space the store alone
/// takes.
pub(crate) struct Held {
    units: usize,
    /// Of the entries: what `crateshare.max-size` limits.
    bytes: u64,
    /// Of the incremental caches the checkouts share.
    incremental: u64,
}

impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} units, {}", self.units, size(self.bytes))?;
        if self.incremental > 0 {
            write!(f, "; incremental caches, {}", size(self.incremental))?;
        }
        Ok(())
    }
}

pub(crate) fn measure(store: &Store) -> Held {
    // 只问文件属性，不读清单：几万个小文件的内容不在系统缓存里时，读一遍比问属性慢一倍
    let (mut units, mut bytes) = (0, 0);
    let dirs = |dir: &Path| fs::read_dir(dir).into_iter().flatten().flatten();
    for prefix in dirs(&store.root().join("units")) {
        for unit in dirs(&prefix.path()) {
            for entry in dirs(&unit.path().join("entries")) {
                units += 1;
                bytes += gc::tree_bytes(&entry.path());
            }
        }
    }
    Held {
        units,
        bytes,
        incremental: gc::tree_bytes(&store.root().join(crateshare_store::incremental::SHARED)),
    }
}

/// Removes a cleared store directory, whose files may be read-only, without
/// following symlinks or changing permissions of symlink targets.
fn remove_tree(dir: &Path) -> io::Result<()> {
    crateshare_store::incremental::safe_remove_tree(dir)
}

/// Says so when the `cargo` found first on `PATH` does not run crateshare,
/// as when a rustup installed by a package manager comes before the Cargo
/// home: builds started as `cargo …` then skip it.
fn warn_shadowed(layout: &Layout) {
    if let Some(first) = shadowing_cargo(layout, &env::var_os("PATH").unwrap_or_default()) {
        println!(
            "on PATH: `cargo` is {}, found before {}, and does not run crateshare; \
             put {} first in PATH, or make that `cargo` run {}",
            first.display(),
            layout.cargo().display(),
            layout.bin.display(),
            layout.cargo().display()
        );
    }
}

/// The `cargo` found first on `path` (a `PATH`) when it is neither the
/// launcher nor a short script naming it, as a wrapper put first to reach
/// it is.
fn shadowing_cargo(layout: &Layout, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let launcher = layout.cargo();
    let first = env::split_paths(path)
        .map(|dir| dir.join(exe("cargo")))
        .find(|p| p.is_file())?;
    let same = matches!(
        (fs::canonicalize(&first), fs::canonicalize(&launcher)),
        (Ok(a), Ok(b)) if a == b
    );
    if same || is_launcher(layout, &first) {
        return None;
    }
    // 转给启动器的包装脚本里写着它的路径
    let names_launcher = fs::read(&first).is_ok_and(|bytes| {
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        bytes.len() < 4096
            && (has(launcher.to_string_lossy().as_bytes()) || has(b".cargo/bin/cargo"))
    });
    (!names_launcher).then_some(first)
}

fn is_launcher(layout: &Layout, path: &Path) -> bool {
    same_content(path, &layout.installed("crateshare-launcher"))
}

fn same_content(a: &Path, b: &Path) -> bool {
    match (fs::read(a), fs::read(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Puts a copy of `src` at `dst` by renaming a new file over it, never
/// writing into the file at `dst`, which may be a link to another program.
fn place(src: &Path, dst: &Path) -> Result<()> {
    if same_content(src, dst) {
        return Ok(());
    }
    mkdir(dst.parent().unwrap())?;
    let tmp = dst.with_extension("crateshare-tmp");
    let _ = fs::remove_file(&tmp);
    fs::copy(src, &tmp)
        .and_then(|_| replace(&tmp, dst))
        .map_err(|e| format!("cannot install `{}`: {e}", dst.display()))
}

#[cfg(not(windows))]
fn replace(new: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(new, dst)
}

/// Windows does not replace a program that runs, as `cargo` does while it
/// runs `cargo crateshare update`, but lets it be renamed: it is moved aside first,
/// and removed by the next install.
#[cfg(windows)]
fn replace(new: &Path, dst: &Path) -> io::Result<()> {
    let old = dst.with_extension("crateshare-old");
    let _ = fs::remove_file(&old);
    match fs::rename(new, dst) {
        Ok(()) => Ok(()),
        Err(_) if dst.exists() => {
            fs::rename(dst, &old)?;
            fs::rename(new, dst)
        }
        Err(e) => Err(e),
    }
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove `{}`: {e}", path.display())),
    }
}

fn mkdir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot create `{}`: {e}", dir.display()))
}

pub(crate) fn size(bytes: u64) -> String {
    let gb = bytes as f64 / (1u64 << 30) as f64;
    if gb >= 1.0 {
        format!("{gb:.2} GB")
    } else {
        format!("{:.1} MB", bytes as f64 / (1u64 << 20) as f64)
    }
}

/// `YYYY-MM-DD HH:MM` in UTC.
fn date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // 公历换算（Howard Hinnant 的 civil_from_days）
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date(0), "1970-01-01 00:00 UTC");
        assert_eq!(date(1_796_688_000), "2026-12-08 00:00 UTC");
    }

    #[test]
    fn resolves_build_dir_matching_cargo_precedence_and_templates() {
        let tmp = tempfile::tempdir().unwrap();
        // Cargo 按解析过链接的当前目录找工作区：临时目录带链接时（macOS 默认的 /var/folders），
        // 期望值也要用解析后的路径。Windows 上解析出的是 \\?\ 开头的原样路径，其中 `/` 不算分隔符，
        // 和模板展开的结果比不上，也没有这个问题，照旧用原路径
        #[cfg(unix)]
        let root = tmp.path().canonicalize().unwrap();
        #[cfg(not(unix))]
        let root = tmp.path().to_path_buf();
        let ws = root.join("ws");
        let sub = ws.join("crates/app");
        let home = root.join("cargo-home");
        fs::create_dir_all(sub.join("src")).unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/app\"]\n",
        )
        .unwrap();
        fs::write(
            sub.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(sub.join("src/lib.rs"), "").unwrap();

        let cfg_build: toml::Table = "[build]\nbuild-dir = \"{workspace-root}/custom-build/{workspace-path-hash}\"\ntarget-dir = \"cfg-target\"\n"
            .parse()
            .unwrap();
        let cfg_target: toml::Table = "[build]\ntarget-dir = \"rel-target\"\n".parse().unwrap();

        let cargo_bin = env::var_os("CARGO")
            .map(PathBuf::from)
            .filter(|p| p.is_file());

        // 1. CARGO_BUILD_BUILD_DIR 优先级高于 [build] build-dir 与 CARGO_TARGET_DIR
        let res = resolve_build_dir(
            None,
            &sub,
            Some(&home),
            cargo_bin.as_deref(),
            Some("{cargo-cache-home}/env-build"),
            Some("/ignored/target"),
            &[(ws.clone(), cfg_build.clone())],
        )
        .unwrap();
        assert_eq!(res, home.join("env-build"));

        // 2. [build] build-dir 展开 {workspace-root} 和真实 {workspace-path-hash}（与 Cargo 逐字节一致）
        let expected_hash = workspace_path_hash(&ws);
        assert_eq!(expected_hash.len(), 17);
        assert_eq!(&expected_hash[2..3], std::path::MAIN_SEPARATOR_STR);
        let res = resolve_build_dir(
            None,
            &sub,
            Some(&home),
            cargo_bin.as_deref(),
            None,
            Some("/ignored/target"),
            &[(ws.clone(), cfg_build)],
        )
        .unwrap();
        assert_eq!(res, ws.join("custom-build").join(&expected_hash));

        // 3. 无配置时默认解析为 <workspace_root>/target（使指向外卷的 target 软链接可被判卷）
        let default_res = resolve_build_dir(
            None,
            &sub,
            Some(&home),
            cargo_bin.as_deref(),
            None,
            None,
            &[],
        )
        .unwrap();
        assert_eq!(default_res, ws.join("target"));
        #[cfg(unix)]
        {
            let ext_target = root.join("external-target");
            fs::create_dir_all(&ext_target).unwrap();
            std::os::unix::fs::symlink(&ext_target, ws.join("target")).unwrap();
            assert!(crateshare_store::same_volume(&default_res, &ext_target));
        }

        // 4. 嵌套独立工作区（外层 [workspace] exclude 了内层）：必须选内层根及其 target，绝不爬到外层
        let outer = root.join("outer");
        let inner = outer.join("inner");
        let inner_pkg = inner.join("pkg");
        fs::create_dir_all(inner_pkg.join("src")).unwrap();
        fs::write(
            outer.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nexclude = [\"inner\"]\n",
        )
        .unwrap();
        fs::write(
            inner.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"pkg\"]\n",
        )
        .unwrap();
        fs::write(
            inner_pkg.join("Cargo.toml"),
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(inner_pkg.join("src/lib.rs"), "").unwrap();
        let nested_res =
            resolve_build_dir(None, &inner, Some(&home), None, None, None, &[]).unwrap();
        assert_eq!(nested_res, inner.join("target"));
        if cargo_bin.is_some() {
            let nested_via_cargo = resolve_build_dir(
                None,
                &inner_pkg,
                Some(&home),
                cargo_bin.as_deref(),
                None,
                None,
                &[],
            )
            .unwrap();
            assert_eq!(
                fs::canonicalize(nested_via_cargo.parent().unwrap()).unwrap(),
                fs::canonicalize(&inner).unwrap()
            );
            assert_eq!(nested_via_cargo.file_name().unwrap(), "target");
        }

        // 4b. 外层 [workspace] exclude 内层单包（无 [workspace]）时：
        //     有 cargo 则按 Cargo 权威解析返回内层单包 target；无 cargo 静态回退则报错拒绝盲猜
        let excluded_solo = outer.join("solo");
        fs::create_dir_all(excluded_solo.join("src")).unwrap();
        fs::write(
            outer.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nexclude = [\"inner\", \"solo\"]\n",
        )
        .unwrap();
        fs::write(
            excluded_solo.join("Cargo.toml"),
            "[package]\nname = \"solo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(excluded_solo.join("src/lib.rs"), "").unwrap();
        assert!(
            resolve_build_dir(None, &excluded_solo, Some(&home), None, None, None, &[]).is_err()
        );
        if cargo_bin.is_some() {
            let solo_via_cargo = resolve_build_dir(
                None,
                &excluded_solo,
                Some(&home),
                cargo_bin.as_deref(),
                None,
                None,
                &[],
            )
            .unwrap();
            assert_eq!(
                fs::canonicalize(solo_via_cargo.parent().unwrap()).unwrap(),
                fs::canonicalize(&excluded_solo).unwrap()
            );
            assert_eq!(solo_via_cargo.file_name().unwrap(), "target");
        }

        // 5. 无 build-dir 时回退 CARGO_TARGET_DIR > [build] target-dir（相对配置目录）
        let res = resolve_build_dir(
            None,
            &sub,
            Some(&home),
            cargo_bin.as_deref(),
            None,
            Some("env-rel-target"),
            &[(ws.clone(), cfg_target.clone())],
        )
        .unwrap();
        assert_eq!(res, sub.join("env-rel-target"));
        let res = resolve_build_dir(
            None,
            &sub,
            Some(&home),
            cargo_bin.as_deref(),
            None,
            None,
            &[(ws.clone(), cfg_target)],
        )
        .unwrap();
        assert_eq!(res, ws.join("rel-target"));

        // 6. 未知模板变量直接报错，不静默猜卷
        let bad: toml::Table = "[build]\nbuild-dir = \"{unknown-var}/out\"\n"
            .parse()
            .unwrap();
        assert!(
            resolve_build_dir(
                None,
                &sub,
                Some(&home),
                cargo_bin.as_deref(),
                None,
                None,
                &[(ws, bad)]
            )
            .is_err()
        );

        // 7. 同目录同时存在 .cargo/config 与 .cargo/config.toml 时，严格与 Cargo 一致只读 .cargo/config
        let cfg_proj = root.join("cfg_precedence");
        fs::create_dir_all(cfg_proj.join("src")).unwrap();
        fs::create_dir_all(cfg_proj.join(".cargo")).unwrap();
        fs::write(
            cfg_proj.join("Cargo.toml"),
            "[package]\nname = \"cfg_precedence\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(cfg_proj.join("src/lib.rs"), "").unwrap();
        fs::write(
            cfg_proj.join(".cargo/config"),
            "[build]\nbuild-dir = \"ext-from-config\"\n",
        )
        .unwrap();
        fs::write(
            cfg_proj.join(".cargo/config.toml"),
            "[build]\nbuild-dir = \"int-from-config-toml\"\n",
        )
        .unwrap();
        let tables = config_tables(&cfg_proj, Some(&home)).unwrap();
        let resolved_static =
            resolve_build_dir(None, &cfg_proj, Some(&home), None, None, None, &tables).unwrap();
        assert_eq!(resolved_static, cfg_proj.join("ext-from-config"));
        if cargo_bin.is_some() {
            if let Ok(Some(meta)) = cargo_metadata_dirs(&cfg_proj, cargo_bin.as_deref()) {
                let effective = meta.build_directory.unwrap_or(meta.target_directory);
                assert_eq!(effective.file_name().unwrap(), "ext-from-config");
            } else {
                panic!("cargo metadata should resolve build_directory from .cargo/config");
            }
        }

        // 8. 配置含 `include` 时显式检出，防止清库漏读被包含的 store/build-dir
        let inc_proj = root.join("inc_proj");
        fs::create_dir_all(inc_proj.join(".cargo")).unwrap();
        fs::write(
            inc_proj.join(".cargo/config.toml"),
            "include = [\"extra.toml\"]\n",
        )
        .unwrap();
        let inc_tables = config_tables(&inc_proj, Some(&home)).unwrap();
        assert!(has_config_include(&inc_tables));
    }

    #[test]
    fn a_cargo_before_the_launcher_on_path_is_told() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("cargo-home");
        let layout = Layout {
            bin: home.join("bin"),
            dir: home.join("crateshare"),
        };
        let launcher = [b"launcher ".as_slice(), common::LAUNCHER_MARKER].concat();
        fs::create_dir_all(layout.installed("x").parent().unwrap()).unwrap();
        fs::create_dir_all(&layout.bin).unwrap();
        fs::write(layout.installed("crateshare-launcher"), &launcher).unwrap();
        fs::write(layout.cargo(), &launcher).unwrap();
        // 包管理器装的 rustup：它的 cargo 不经过启动器
        let brew = tmp.path().join("brew");
        fs::create_dir_all(&brew).unwrap();
        fs::write(
            brew.join(exe("cargo")),
            b"#!/bin/sh\nexec /opt/rustup/libexec/cargo \"$@\"\n",
        )
        .unwrap();
        let path = |dirs: &[&Path]| env::join_paths(dirs).unwrap();
        assert_eq!(
            shadowing_cargo(&layout, &path(&[&brew, &layout.bin])),
            Some(brew.join(exe("cargo")))
        );
        assert_eq!(shadowing_cargo(&layout, &path(&[&layout.bin, &brew])), None);
        assert_eq!(
            shadowing_cargo(&layout, &path(&[&tmp.path().join("none")])),
            None
        );
        // 放在前面转给启动器的脚本
        let script = format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", layout.cargo().display());
        fs::write(brew.join(exe("cargo")), script).unwrap();
        assert_eq!(shadowing_cargo(&layout, &path(&[&brew, &layout.bin])), None);
    }

    #[test]
    fn install_retry_after_interrupted_legacy_upgrade_preserves_rustup_proxy() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("cargo-home");
        let layout = Layout {
            bin: home.join("bin"),
            dir: home.join("crateshare"),
        };
        let release = tmp.path().join("release");
        fs::create_dir_all(&layout.bin).unwrap();
        fs::create_dir_all(&release).unwrap();

        let rustup_bytes = b"real-rustup-proxy-binary";
        let rustup_bin = layout.bin.join(exe("rustup"));
        fs::write(&rustup_bin, rustup_bytes).unwrap();
        fs::hard_link(&rustup_bin, layout.cargo()).unwrap();

        let new_launcher_bytes =
            [b"new-launcher-payload ".as_slice(), common::LAUNCHER_MARKER].concat();
        fs::write(release.join(exe("cargo")), b"new-cargo-bin").unwrap();
        fs::write(release.join(exe("cargo-crateshare")), b"new-tool-bin").unwrap();
        fs::write(
            release.join(exe("crateshare-launcher")),
            &new_launcher_bytes,
        )
        .unwrap();

        // 首次安装：真实 rustup 代理被安全备份到 layout.proxy()
        install(&layout, Some(release.clone()), true).unwrap();
        assert_eq!(fs::read(layout.proxy()).unwrap(), rustup_bytes);
        assert_eq!(fs::read(layout.cargo()).unwrap(), new_launcher_bytes);

        // 模拟升级中断：私有 installed/crateshare-launcher 已是新版，但 bin/cargo 仍是无新标记的旧 launcher
        // （即便字节里包含 rustup / RUSTUP_HOME 字符串，也不是真实 rustup）
        let legacy_launcher_bytes = b"legacy-launcher-without-marker rustup RUSTUP_HOME";
        fs::write(layout.cargo(), legacy_launcher_bytes).unwrap();

        // 重试安装：绝不能用旧 launcher 覆盖 layout.proxy()
        install(&layout, Some(release), true).unwrap();
        assert_eq!(fs::read(layout.proxy()).unwrap(), rustup_bytes);
        assert_eq!(fs::read(layout.cargo()).unwrap(), new_launcher_bytes);

        // 卸载后 bin/cargo 恢复为真实 rustup 代理，而非旧 launcher
        uninstall(&layout).unwrap();
        assert_eq!(fs::read(layout.cargo()).unwrap(), rustup_bytes);
        assert!(!layout.proxy().exists());
    }

    #[test]
    fn find_store_rejects_include_even_when_home_sets_store_and_uses_workspace_git_root() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_bin = env::var_os("CARGO")
            .map(PathBuf::from)
            .filter(|p| p.is_file());

        // 1. $CARGO_HOME/config.toml 配了 store A，项目 .cargo/config.toml 含 include 覆盖为 store B：
        //    即便传了 --build-dir，也必须在读取 store A 前直接报错要求 --store，绝不误选 store A
        let home = tmp.path().join("home-cargo");
        let proj = tmp.path().join("inc-override");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(proj.join(".cargo")).unwrap();
        fs::write(
            home.join("config.toml"),
            "[crateshare]\nstore = \"/store-from-home-a\"\n",
        )
        .unwrap();
        fs::write(
            proj.join(".cargo/config.toml"),
            "include = [\"override.toml\"]\n",
        )
        .unwrap();
        fs::write(
            proj.join(".cargo/override.toml"),
            "[crateshare]\nstore = \"/store-from-include-b\"\n",
        )
        .unwrap();
        let err = find_store_in(
            Some(&proj.join("target")),
            &proj,
            Some(&home),
            cargo_bin.as_deref(),
            None,
            None,
            None,
            None,
        )
        .err()
        .expect("include in project config must fail before returning home store A");
        assert!(
            err.contains("`include`") && err.contains("--store"),
            "{err}"
        );

        // 2. 工作区 A 包含 Git 子模块成员 B（真实子模块无 commondir），以及被 exclude 的独立子模块工作区 C：
        //    - 在成员 B 目录运行必须沿工作区根 A 命中 A/.git/crateshare；
        //    - 在自成工作区的子模块 C（无 commondir）运行必须命中 A/.git/modules/sub_c/crateshare，绝不清到 A/.git/crateshare
        let ws_a = tmp.path().join("ws_a");
        let sub_b = ws_a.join("sub");
        let sub_c = ws_a.join("sub_c");
        let sub_b_git = ws_a.join(".git/modules/sub");
        let sub_c_git = ws_a.join(".git/modules/sub_c");
        fs::create_dir_all(&sub_b_git).unwrap();
        fs::create_dir_all(&sub_c_git).unwrap();
        fs::create_dir_all(sub_b.join("src")).unwrap();
        fs::create_dir_all(sub_c.join("src")).unwrap();
        fs::write(
            ws_a.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"sub\"]\nexclude = [\"sub_c\"]\n",
        )
        .unwrap();
        fs::write(
            sub_b.join("Cargo.toml"),
            "[package]\nname = \"sub\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(sub_b.join("src/lib.rs"), "").unwrap();
        fs::write(sub_b.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();

        fs::write(
            sub_c.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\n[package]\nname = \"sub_c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(sub_c.join("src/lib.rs"), "").unwrap();
        fs::write(sub_c.join(".git"), "gitdir: ../.git/modules/sub_c\n").unwrap();

        if cargo_bin.is_some() {
            // cargo_home = None 模拟 CARGO_HOME 位于另一卷而走 Git 回退
            let found_b = find_store_in(
                None,
                &sub_b,
                None,
                cargo_bin.as_deref(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let Found::Store(dir_b) = found_b else {
                panic!("expected external-volume git fallback store for workspace member sub_b");
            };
            assert_eq!(
                fs::canonicalize(dir_b.parent().unwrap()).unwrap(),
                fs::canonicalize(ws_a.join(".git")).unwrap()
            );
            assert_eq!(dir_b.file_name().unwrap(), "crateshare");

            let found_c = find_store_in(
                None,
                &sub_c,
                None,
                cargo_bin.as_deref(),
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let Found::Store(dir_c) = found_c else {
                panic!(
                    "expected external-volume git fallback store for standalone submodule sub_c"
                );
            };
            assert_eq!(
                fs::canonicalize(dir_c.parent().unwrap()).unwrap(),
                fs::canonicalize(&sub_c_git).unwrap()
            );
            assert_eq!(dir_c.file_name().unwrap(), "crateshare");
        }
    }
}
