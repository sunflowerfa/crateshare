//! Stands in for the rustup `cargo` proxy in `$CARGO_HOME/bin`.
//!
//! Picks the toolchain the way the proxy does (`cargo +toolchain`,
//! `RUSTUP_TOOLCHAIN`, `rust-toolchain.toml`, overrides, the default), then
//! runs crateshare driving that toolchain's rustc. Runs the proxy instead,
//! that is the toolchain's own Cargo, when the toolchain's rustc is older
//! than crateshare supports, when it cannot be found, or with
//! `CRATESHARE=stock`.

#![allow(
    clippy::disallowed_methods,
    reason = "a launcher reads its environment directly, there is no Cargo config yet"
)]

mod common;

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::Layout;

/// The oldest rustc crateshare is tested with.
const MIN_RUSTC: (u32, u32) = (1, 95);

/// Set while running rustup, so a rustup that is really this launcher (an
/// install that wrote through the proxy's hard link) does not start itself
/// again and again.
const GUARD: &str = "__CRATESHARE_LAUNCHER";

#[used]
static LAUNCHER_MARKER_EMBED: &[u8] = common::LAUNCHER_MARKER;

fn main() {
    // 按启动器自己所在的位置找安装，不看 CARGO_HOME：它可以指向别处（CI 常按项目设），
    // rustup 代理那时照样能跑，这里也得能跑；位置看不出来时才退回 CARGO_HOME
    let layout = env::current_exe()
        .ok()
        .and_then(|exe| Layout::of_launcher(&exe))
        .or_else(Layout::new);
    let Some(layout) = layout else {
        fail("cannot find the Cargo home directory");
    };
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let proxy = layout.proxy();
    let cargo = layout.installed("cargo");
    if env::var_os("CRATESHARE").is_some_and(|v| v == "stock")
        || env::var_os(GUARD).is_some()
        || !cargo.exists()
    {
        run(&proxy, &args);
    }
    raise_fd_limit();

    // `cargo +toolchain` 交给 rustup 解析，和代理一样
    let mut rest = args.as_slice();
    let mut toolchain = env::var_os("RUSTUP_TOOLCHAIN");
    if let Some(name) = args
        .first()
        .and_then(|a| a.to_str())
        .and_then(|a| a.strip_prefix('+'))
    {
        toolchain = Some(name.into());
        rest = &args[1..];
    }
    let rustup_home = env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| home::rustup_home().ok());
    let Some(rustup_home) = rustup_home else {
        run(&proxy, &args);
    };
    let Some((name, dir)) = resolve(&layout, &rustup_home, toolchain.as_deref()) else {
        run(&proxy, &args);
    };
    if !supported(&layout, &dir) {
        run(&proxy, &args);
    }
    // 和代理一样设全名与 RUSTUP_HOME：cargo 拿它们给 `rustc -vV` 的缓存做键，
    // 下面起的每个 rustc 代理也就都落到同一个工具链。CARGO_HOME 代理也会设，
    // 构建脚本和测试里读它的（如再调起 rustup 的 cargo）靠这一项
    // SAFETY: single-threaded, before anything else reads the environment.
    unsafe {
        env::set_var("RUSTUP_TOOLCHAIN", name);
        env::set_var("RUSTUP_HOME", &rustup_home);
        if env::var_os("CARGO_HOME").is_none() {
            if let Some(home) = layout.bin.parent() {
                env::set_var("CARGO_HOME", home);
            }
        }
    }
    let command = subcommand(rest);
    stop_warm(command);
    update_daily(&layout);
    run(&cargo, rest);
}

/// Starts `cargo-crateshare update --auto` in the background at most once a day,
/// for a release of crateshare, outside CI and unless `CRATESHARE_UPDATE=0`.
/// It reads `crateshare.update` itself, and does nothing when it is off.
fn update_daily(layout: &Layout) {
    if option_env!("CRATESHARE_RELEASE").is_none()
        || env::var_os("CI").is_some()
        || env::var_os("CRATESHARE_UPDATE").is_some_and(|v| v == "0" || v == "false")
    {
        return;
    }
    let stamp = layout.dir.join("update-checked");
    let fresh = fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < 24 * 3600);
    // 先记下时间：失败了也不在每次构建时重试
    if fresh || fs::write(&stamp, b"").is_err() {
        return;
    }
    let Ok(log) = fs::File::create(layout.dir.join("update.log")) else {
        return;
    };
    let out = log.try_clone().map(Stdio::from).unwrap_or(Stdio::null());
    let mut cmd = Command::new(layout.installed("cargo-crateshare"));
    cmd.args(["update", "--auto"])
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(Stdio::from(log));
    #[cfg(unix)]
    {
        // 自成一组：不跟着这次构建收到的 Ctrl-C 一起退出
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let _ = cmd.spawn();
}

/// The subcommand Cargo is run with.
fn subcommand(args: &[OsString]) -> Option<&str> {
    let mut it = args.iter().filter_map(|a| a.to_str());
    loop {
        match it.next() {
            Some(a) if WITH_VALUE.contains(&a) => {
                it.next();
            }
            Some(a) if a.starts_with('-') => {}
            other => return other,
        }
    }
}

/// Subcommands that build, and wait for the lock of the build directory.
const BUILDS: &[&str] = &[
    "build", "b", "check", "c", "clippy", "test", "t", "run", "r", "bench", "rustc", "doc", "d",
    "fix",
];

/// Global options taking a value, before the subcommand.
const WITH_VALUE: &[&str] = &["-Z", "-C", "--config", "--color"];

/// Asks `cargo crateshare warm`, when it runs in the build directory of this
/// checkout, to stop for this build: it would hold the build directory's
/// lock for as long as rustc takes on one unit.
fn stop_warm(command: Option<&str>) {
    if !command.is_some_and(|c| BUILDS.contains(&c)) {
        return;
    }
    let mut dirs: Vec<PathBuf> = ["CARGO_BUILD_BUILD_DIR", "CARGO_TARGET_DIR"]
        .iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .collect();
    if let Ok(cwd) = env::current_dir() {
        dirs.extend(cwd.ancestors().map(|d| d.join("target")));
    }
    for dir in dirs {
        let dir = dir.join("crateshare");
        // 预热过的构建目录才留标记；不看有没有在跑，留着的标记只对之后启动的预热无效
        if dir.join("warm.lock").is_file() {
            let _ = fs::write(dir.join("warm.stop"), b"");
            return;
        }
    }
}

/// The full name and directory of the toolchain rustup would pick.
fn resolve(
    layout: &Layout,
    rustup_home: &Path,
    requested: Option<&OsStr>,
) -> Option<(OsString, PathBuf)> {
    if let Some(name) = requested {
        // 绝对路径或已安装的全名：不用再问 rustup
        let dir = Path::new(name);
        if dir.is_absolute() {
            return Some((name.to_owned(), dir.to_path_buf()));
        }
        let dir = rustup_home.join("toolchains").join(name);
        if dir.join("bin").is_dir() {
            return Some((name.to_owned(), dir));
        }
    }
    let mut rustup = Command::new(layout.bin.join(common::exe("rustup")));
    rustup
        .args(["show", "active-toolchain"])
        .env(GUARD, "1")
        .env("RUSTUP_HOME", rustup_home)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some(name) = requested {
        rustup.env("RUSTUP_TOOLCHAIN", name);
    }
    let out = rustup.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8(out.stdout).ok()?;
    let name = stdout.split_whitespace().next()?;
    let dir = rustup_home.join("toolchains").join(name);
    dir.join("bin").is_dir().then(|| (name.into(), dir))
}

/// Whether the toolchain's rustc is one crateshare can drive. Versions are
/// remembered by rustc's modification time, in `crateshare/toolchains.txt`.
fn supported(layout: &Layout, toolchain: &Path) -> bool {
    let rustc = toolchain.join("bin").join(common::exe("rustc"));
    let Ok(mtime) = fs::metadata(&rustc).and_then(|m| m.modified()) else {
        return false;
    };
    let stamp = format!("{}\t{mtime:?}", rustc.display());
    let cache = layout.dir.join("toolchains.txt");
    let known = fs::read_to_string(&cache).unwrap_or_default();
    let version = match known
        .lines()
        .find_map(|l| l.strip_prefix(&stamp)?.strip_prefix('\t'))
    {
        Some(v) => v.to_owned(),
        None => {
            let Ok(out) = Command::new(&rustc).arg("-V").stdin(Stdio::null()).output() else {
                return false;
            };
            let text = String::from_utf8_lossy(&out.stdout);
            let Some(v) = text.split_whitespace().nth(1) else {
                return false;
            };
            let mut lines: Vec<&str> = known
                .lines()
                .filter(|l| !l.starts_with(&format!("{}\t", rustc.display())))
                .collect();
            let line = format!("{stamp}\t{v}");
            lines.push(&line);
            let _ = fs::write(&cache, lines.join("\n") + "\n");
            v.to_owned()
        }
    };
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u32>());
    match (parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= MIN_RUSTC,
        _ => false,
    }
}

/// Replaces this process with `program`, or runs it and exits with its
/// status where processes cannot be replaced.
fn run(program: &Path, args: &[OsString]) -> ! {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        fail(&format!("cannot run `{}`: {e}", program.display()));
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(101)),
        Err(e) => fail(&format!("cannot run `{}`: {e}", program.display())),
    }
}

#[allow(
    clippy::print_stderr,
    reason = "the launcher has no shell to report through"
)]
fn fail(msg: &str) -> ! {
    eprintln!("error: crateshare launcher: {msg}");
    std::process::exit(101)
}

/// Raises the soft limit on open files to the hard limit: builds of large
/// workspaces hold a lock file open per unit, more than macOS's default
/// limit of 256.
#[cfg(unix)]
fn raise_fd_limit() {
    // SAFETY: libc calls on locals.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return;
        }
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut wanted = limit.rlim_max;
        // macOS 不接受超过 kern.maxfilesperproc 的软上限
        #[cfg(target_os = "macos")]
        {
            let mut max: libc::c_int = 0;
            let mut size = std::mem::size_of::<libc::c_int>();
            if libc::sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&raw mut max).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            ) == 0
                && max > 0
            {
                wanted = wanted.min(max as libc::rlim_t);
            }
        }
        if wanted > limit.rlim_cur {
            limit.rlim_cur = wanted;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

#[cfg(not(unix))]
fn raise_fd_limit() {}
