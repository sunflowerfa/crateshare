//! `cargo rust`: installs cargo-rust, and inspects and clears the store of
//! build units it shares between the checkouts of a project.
//!
//! ```text
//! cargo-rust install [--from <dir>]   put cargo-rust in place of the rustup `cargo` proxy
//! cargo rust uninstall                put the proxy back
//! cargo rust status                   whether it is installed, and the store used here
//! cargo rust sources <file>           where the units linked into a program came from
//! cargo rust clear [--yes]            empty the store used here
//! cargo rust gc [--max <size>]        remove what the checkouts in use do not need
//! cargo rust warm <build-dir>         warm the incremental caches of restored units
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
mod report;
mod warm;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use cargo_rust_store::{FORMAT, Units, hash_file, load_units};
use common::{Layout, exe};

type Result<T> = std::result::Result<T, String>;

fn main() {
    let mut args: Vec<String> = env::args().skip(1).collect();
    // 作为 `cargo rust` 运行时，cargo 把子命令名当第一个参数传进来
    if args.first().map(String::as_str) == Some("rust") {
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
                opts.max = Some(gc::parse_size(&s).ok_or(format!("not a size: `{s}`"))?);
            }
            "--dry-run" | "-n" => opts.dry_run = true,
            "--auto" => opts.auto = true,
            "--old-formats" => opts.old_formats = true,
            "-h" | "--help" => words = vec!["help".to_owned()],
            _ => words.push(arg),
        }
    }
    let layout = Layout::new().ok_or("cannot find the Cargo home directory")?;
    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["install"] => install(&layout, opts.from),
        ["uninstall"] => uninstall(&layout),
        ["status"] | [] => status(&layout, &opts),
        ["sources", file] => sources(Path::new(file), &opts),
        ["clear"] => clear(&opts),
        ["gc"] => {
            let (dir, max) = match find_store(&opts)? {
                Found::Store(dir) => (dir, configured_max()?),
                Found::Off(why) => return Err(format!("no store here ({why})")),
            };
            gc::gc(
                &dir,
                opts.max.or(max),
                opts.dry_run,
                opts.auto,
                opts.old_formats,
                &configured_private()?,
            )
        }
        ["warm", build] => warm::warm(Path::new(build)),
        ["why"] => report::why(opts.build_dir.as_deref()),
        ["usage"] => match find_store(&opts)? {
            Found::Store(dir) => report::usage(&dir),
            Found::Off(why) => Err(format!("no store here ({why})")),
        },
        _ => {
            println!("{}", HELP);
            Ok(())
        }
    }
}

const HELP: &str = "\
usage: cargo rust <command>

  install [--from <dir>]  put cargo-rust in place of the rustup `cargo` proxy
  uninstall               put the rustup proxy back
  status                  whether cargo-rust is installed, and the store used here
  why                     what the last build here compiled rather than restored,
                          and why (the file or dependency that changed)
  usage                   the size of the store and of each checkout using it
  sources <file>          where the units linked into a program came from
  clear [--yes]           empty the store used here
  gc [--max <size>]       remove the entries the checkouts in use do not need,
                          down to the limit (`cargo-rust.max-size`); -n to see;
                          --old-formats removes stores of older formats too
  warm <build-dir>        compile again the units a build there restored, for
                          their incremental caches (Cargo runs it after such
                          a build; `cargo-rust.warm-incremental = false` stops it)

  --store <dir>           the store, when not found from the current directory
  --build-dir <dir>       for `sources` and `why`, the build directory

Set CARGO_RUST=0 to build without the store, CARGO_RUST=stock to run the
toolchain's own Cargo.";

#[derive(Default)]
struct Opts {
    from: Option<PathBuf>,
    store: Option<PathBuf>,
    build_dir: Option<PathBuf>,
    yes: bool,
    max: Option<u64>,
    dry_run: bool,
    auto: bool,
    old_formats: bool,
}

/// The programs a release of cargo-rust consists of.
const PROGRAMS: [&str; 3] = ["cargo", "cargo-rust", "cargo-rust-launcher"];

fn install(layout: &Layout, from: Option<PathBuf>) -> Result<()> {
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
    let cargo = layout.cargo();
    let launcher = from.join(exe("cargo-rust-launcher"));
    let proxy = layout.proxy();
    if cargo.exists() && !is_launcher(layout, &cargo) && !same_content(&cargo, &launcher) {
        // ~/.cargo/bin/cargo 是 rustup 本体的硬链接：只能改名挪走，原地写会把 rustup 一起改掉
        mkdir(proxy.parent().unwrap())?;
        keep_proxy(&cargo, &proxy)?;
        println!("kept the rustup proxy as {}", proxy.display());
    } else if !proxy.exists() {
        return Err(format!(
            "`{}` is not a rustup proxy and no proxy was kept before; install rustup first",
            cargo.display()
        ));
    }
    for name in PROGRAMS {
        place(&from.join(exe(name)), &layout.installed(name))?;
    }
    place(&launcher, &cargo)?;
    place(
        &from.join(exe("cargo-rust")),
        &layout.bin.join(exe("cargo-rust")),
    )?;
    println!("installed cargo-rust: {} now runs it", cargo.display());

    // rustup 自更新会把代理放回去；不让它自动更新，被换回时 `cargo rust status` 能看出来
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
    let cargo = layout.cargo();
    let proxy = layout.proxy();
    if proxy.exists() {
        fs::rename(&proxy, &cargo).map_err(|e| format!("cannot put the rustup proxy back: {e}"))?;
    } else if is_launcher(layout, &cargo) {
        // 没留下代理：rustup 的代理就是 rustup 本体的硬链接，照样建一个
        let rustup = layout.bin.join(exe("rustup"));
        let tmp = cargo.with_extension("cargo-rust-tmp");
        let _ = fs::remove_file(&tmp);
        fs::hard_link(&rustup, &tmp)
            .and_then(|()| fs::rename(&tmp, &cargo))
            .map_err(|e| format!("cannot link `{}` as cargo: {e}", rustup.display()))?;
    }
    let tool = layout.bin.join(exe("cargo-rust"));
    if same_content(&tool, &layout.installed("cargo-rust")) {
        remove(&tool)?;
    }
    for name in PROGRAMS {
        remove(&layout.installed(name))?;
    }
    remove(&layout.dir.join("toolchains.txt"))?;
    for dir in [
        layout.dir.join("bin"),
        layout.dir.join("rustup-proxy"),
        layout.dir.clone(),
    ] {
        let _ = fs::remove_dir(dir);
    }
    println!(
        "uninstalled cargo-rust: {} is the rustup proxy again",
        cargo.display()
    );
    println!("stores of built units are kept; `cargo rust clear` before uninstalling empties one");
    println!("`rustup set auto-self-update enable` turns rustup's automatic self-update back on");
    Ok(())
}

fn status(layout: &Layout, opts: &Opts) -> Result<()> {
    let cargo = layout.cargo();
    if is_launcher(layout, &cargo) {
        println!("installed: {} runs cargo-rust", cargo.display());
    } else if layout.installed("cargo").exists() {
        println!(
            "replaced: {} no longer runs cargo-rust (a rustup update may have put its proxy back); \
             run `{}` again",
            cargo.display(),
            layout.installed("cargo-rust").display()
        );
    } else {
        println!("not installed");
    }
    match find_store(opts)? {
        Found::Store(dir) => {
            let (entries, bytes) = measure(&dir.join(format!("v{FORMAT}")));
            println!(
                "store: {} ({entries} units, {})",
                dir.display(),
                size(bytes)
            );
        }
        Found::Off(why) => println!("store: none here ({why})"),
    }
    Ok(())
}

enum Found {
    Store(PathBuf),
    Off(String),
}

/// The store a build in the current directory uses, found the way Cargo
/// finds it: `[cargo-rust] store` in the nearest `.cargo/config.toml`, else
/// the repository's common git directory.
/// The `[cargo-rust]` tables of the configuration files that apply here,
/// nearest first, with the directory each is relative to.
fn sections() -> Result<Vec<(PathBuf, toml::Table)>> {
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let mut configs: Vec<(PathBuf, PathBuf)> = cwd
        .ancestors()
        .flat_map(|dir| {
            ["config.toml", "config"].map(|name| (dir.join(".cargo").join(name), dir.to_path_buf()))
        })
        .collect();
    if let Ok(home) = home::cargo_home() {
        let base = home.parent().map(Path::to_path_buf).unwrap_or_default();
        configs.push((home.join("config.toml"), base.clone()));
        configs.push((home.join("config"), base));
    }
    let mut out = Vec::new();
    for (file, base) in configs {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let mut table: toml::Table = text
            .parse()
            .map_err(|e| format!("cannot read `{}`: {e}", file.display()))?;
        if let Some(toml::Value::Table(section)) = table.remove("cargo-rust") {
            out.push((base, section));
        }
    }
    Ok(out)
}

/// The size limit of the store, `cargo-rust.max-size`.
fn configured_max() -> Result<Option<u64>> {
    for (_, section) in sections()? {
        if let Some(v) = section.get("max-size").and_then(|v| v.as_str()) {
            return gc::parse_size(v)
                .map(Some)
                .ok_or(format!("`cargo-rust.max-size` is not a size: `{v}`"));
        }
    }
    Ok(None)
}

/// `cargo-rust.private-profiles`, `["dist"]` by default.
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

fn find_store(opts: &Opts) -> Result<Found> {
    if let Some(dir) = &opts.store {
        return Ok(Found::Store(dir.clone()));
    }
    if env::var_os("CARGO_RUST").is_some_and(|v| v == "0") {
        return Ok(Found::Off("CARGO_RUST=0".into()));
    }
    let (mut enabled, mut store) = (None, None);
    for (base, section) in sections()? {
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
        return Ok(Found::Off("cargo-rust.enabled = false".into()));
    }
    if let Some(dir) = store {
        return Ok(Found::Store(dir));
    }
    let git = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok());
    match git {
        Some(dir) => Ok(Found::Store(PathBuf::from(dir.trim()).join("cargo-rust"))),
        None => Ok(Found::Off(
            "not in a git repository and no `[cargo-rust] store` configured".into(),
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
            .find(|d| d.join("cargo-rust").join("units.json").is_file())
            .ok_or("no unit records above this file; pass --build-dir")?
            .to_path_buf(),
    };
    let units: Units = load_units(&build_dir.join("cargo-rust").join("units.json"));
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
            "`{}` was not built by cargo-rust in `{}`",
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
    let (entries, bytes) = measure(&current);
    if !opts.yes {
        println!(
            "{} holds {entries} units ({}); run with --yes to remove them",
            dir.display(),
            size(bytes)
        );
        return Ok(());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let doomed = dir.join(format!("v{FORMAT}.cleared-{}-{stamp}", std::process::id()));
    fs::rename(&current, &doomed).map_err(|e| format!("cannot clear `{}`: {e}", dir.display()))?;
    remove_tree(&doomed).map_err(|e| format!("cannot remove `{}`: {e}", doomed.display()))?;
    println!(
        "removed {entries} units ({}) from {}",
        size(bytes),
        dir.display()
    );
    Ok(())
}

/// The number of entries in a store directory and the bytes of their files.
/// Restored copies share blocks with the entries on file systems that clone,
/// so this is more than the disk space the store alone takes.
pub(crate) fn measure(dir: &Path) -> (u64, u64) {
    let (mut entries, mut bytes) = (0, 0);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(list) = fs::read_dir(&d) else {
            continue;
        };
        for e in list.flatten() {
            let Ok(meta) = e.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(e.path());
            } else {
                bytes += meta.len();
                if e.file_name() == "manifest.json" {
                    entries += 1;
                }
            }
        }
    }
    (entries, bytes)
}

/// Removes a cleared store directory, whose files are read-only.
fn remove_tree(dir: &Path) -> io::Result<()> {
    if fs::remove_dir_all(dir).is_ok() {
        return Ok(());
    }
    // Windows 删不掉只读文件：先改成可写再删
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d)?.flatten() {
            let path = e.path();
            if e.file_type()?.is_dir() {
                stack.push(path);
            } else {
                let mut perm = fs::metadata(&path)?.permissions();
                #[allow(clippy::permissions_set_readonly_false, reason = "about to delete it")]
                perm.set_readonly(false);
                fs::set_permissions(&path, perm)?;
            }
        }
    }
    fs::remove_dir_all(dir)
}

fn is_launcher(layout: &Layout, path: &Path) -> bool {
    same_content(path, &layout.installed("cargo-rust-launcher"))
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
    let tmp = dst.with_extension("cargo-rust-tmp");
    let _ = fs::remove_file(&tmp);
    fs::copy(src, &tmp)
        .and_then(|_| fs::rename(&tmp, dst))
        .map_err(|e| format!("cannot install `{}`: {e}", dst.display()))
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
}
