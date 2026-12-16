//! Self-healing guard that restores the `crateshare` launcher if `rustup self
//! update` overwrites `$CARGO_HOME/bin/cargo` with the rustup proxy.
//!
//! - macOS: installs a user `LaunchAgent` plist with `WatchPaths` watching
//!   `$CARGO_HOME/bin` and invoking `cargo-crateshare guard-run`.
//! - Linux: installs a user `systemd` `.path` + `.service` unit watching
//!   `$CARGO_HOME/bin` and invoking `cargo-crateshare guard-run`.
//! - Serialization against `uninstall` and concurrent triggers is enforced by
//!   an OS file lock (`$CARGO_HOME/crateshare/guard.lock`) plus a sentinel file
//!   (`guard.enabled`).

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::common::{Layout, exe, is_crateshare_launcher_bytes};

#[cfg(any(target_os = "macos", all(test, unix)))]
const MACOS_LABEL: &str = "com.github.crateshare.guard";
#[cfg(target_os = "linux")]
const SYSTEMD_UNIT: &str = "crateshare-guard";
/// Sentinel file created by `install` and removed first by `uninstall`.
const SENTINEL: &str = "guard.enabled";
/// Lock file shared between `guard-run`, `install`, and `uninstall`.
const LOCK_FILE: &str = "guard.lock";
/// Outer lock file serializing complete `install` and `uninstall` flows
/// against each other; never acquired by `guard-run` so stopping the OS guard
/// service during `uninstall` cannot deadlock.
const LOCK_LIFECYCLE: &str = "lifecycle.lock";
/// Max wait when `$CARGO_HOME/bin/cargo` is momentarily absent during
/// `rustup`'s remove-then-hardlink update window.
const PROXY_WAIT_ATTEMPTS: usize = 50;
const PROXY_WAIT_INTERVAL: Duration = Duration::from_millis(100);

/// Outcome of attempting to install the guard.
#[derive(Debug, PartialEq, Eq)]
pub enum GuardOutcome {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Installed(PathBuf),
    Skipped(&'static str),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Unavailable(String),
}

/// Current state of the guard for `cargo crateshare status`.
#[derive(Debug, PartialEq, Eq)]
pub enum GuardStatus {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Active(PathBuf),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Inactive,
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Unsupported,
}

/// Escapes XML text content for a macOS LaunchAgent plist.
#[cfg(any(target_os = "macos", all(test, unix)))]
pub(crate) fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escapes a path value for systemd directives like `PathChanged=`, where `%`
/// introduces specifiers.
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) fn systemd_escape_path(s: &str) -> String {
    s.replace('%', "%%")
}

/// Escapes an `ExecStart=` argument for systemd, doubling both `%` (specifiers)
/// and `$` (environment variable expansion like `${USER}`).
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) fn systemd_escape_arg(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' | '"' => {
                out.push('\\');
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Renders a macOS `LaunchAgent` plist watching `layout.bin` and running
/// `<installed crateshare> guard-run`.
#[cfg(any(target_os = "macos", all(test, unix)))]
pub(crate) fn render_macos_plist(layout: &Layout) -> String {
    let tool_xml = xml_escape(&layout.installed("cargo-crateshare").to_string_lossy());
    let bin_xml = xml_escape(&layout.bin.to_string_lossy());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
           <key>Label</key><string>{MACOS_LABEL}</string>\n\
           <key>ProgramArguments</key><array><string>{tool_xml}</string><string>guard-run</string></array>\n\
           <key>WatchPaths</key><array><string>{bin_xml}</string></array>\n\
           <key>RunAtLoad</key><true/>\n\
         </dict>\n\
         </plist>\n"
    )
}

/// Renders Linux systemd user `.path` and `.service` unit files.
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(crate) fn render_systemd_units(layout: &Layout) -> (String, String) {
    let bin = systemd_escape_path(&layout.bin.to_string_lossy());
    let tool_arg = systemd_escape_arg(&layout.installed("cargo-crateshare").to_string_lossy());
    let path_unit = format!(
        "[Unit]\n\
         Description=Restore crateshare launcher if cargo is replaced\n\
         \n\
         [Path]\n\
         PathChanged={bin}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    );
    let service_unit = format!(
        "[Unit]\n\
         Description=Restore crateshare launcher if cargo is replaced\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={tool_arg} guard-run\n"
    );
    (path_unit, service_unit)
}

fn sentinel_path(layout: &Layout) -> PathBuf {
    layout.dir.join(SENTINEL)
}

fn lock_path(layout: &Layout) -> PathBuf {
    layout.dir.join(LOCK_FILE)
}

fn lifecycle_lock_path(layout: &Layout) -> PathBuf {
    layout.dir.join(LOCK_LIFECYCLE)
}

/// Takes the outer exclusive OS lock serializing complete `install` and
/// `uninstall` flows against each other. `guard-run` never acquires this lock,
/// so holding it while stopping the OS guard service cannot deadlock.
pub fn lock_lifecycle(layout: &Layout) -> io::Result<fs::File> {
    fs::create_dir_all(&layout.dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lifecycle_lock_path(layout))?;
    file.lock()?;
    Ok(file)
}

/// Takes an exclusive OS lock serializing `guard-run`, `install`, and
/// `uninstall` so upgrades and removals never race with the watcher.
/// When both locks are needed, always acquire [`lock_lifecycle`] first.
pub fn lock_exclusive(layout: &Layout) -> io::Result<fs::File> {
    fs::create_dir_all(&layout.dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(layout))?;
    file.lock()?;
    Ok(file)
}

/// Public wrapper verifying that `target` is the real `rustup` proxy in
/// `bin_dir` (same inode, symlink resolving to `bin/rustup`, or byte-identical
/// to `bin/rustup`, and never a `crateshare-launcher`), shared by `install`
/// and `guard-run` so neither can ever back up a legacy launcher as the proxy.
pub fn is_verified_rustup_proxy(bin_dir: &Path, target: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(target) else {
        return false;
    };
    let Ok(bytes) = fs::read(target) else {
        return false;
    };
    looks_like_rustup_proxy(bin_dir, target, &meta, &bytes)
}

/// Returns `true` only when `target` is verified to be the real `rustup`
/// executable in `bin_dir` (same inode, symlink resolving to it, or
/// byte-identical content) and never any `crateshare-launcher` binary — even
/// an older launcher lacking `LAUNCHER_MARKER` that contains `"rustup"` /
/// `"RUSTUP_HOME"` strings.
fn looks_like_rustup_proxy(
    bin_dir: &Path,
    target: &Path,
    meta: &fs::Metadata,
    target_bytes: &[u8],
) -> bool {
    if is_crateshare_launcher_bytes(target_bytes) {
        return false;
    }
    let rustup = bin_dir.join(exe("rustup"));
    let Ok(rustup_meta) = fs::metadata(&rustup) else {
        return false;
    };
    #[cfg(unix)]
    if let Ok(tm) = fs::metadata(target) {
        use std::os::unix::fs::MetadataExt;
        if tm.dev() == rustup_meta.dev() && tm.ino() == rustup_meta.ino() {
            return true;
        }
    }
    if meta.file_type().is_symlink() {
        if let (Ok(tc), Ok(rc)) = (fs::canonicalize(target), fs::canonicalize(&rustup)) {
            if tc == rc {
                return true;
            }
        }
    }
    rustup_meta.is_file() && fs::read(&rustup).is_ok_and(|rb| rb == target_bytes)
}

/// Executes one guard pass (invoked by LaunchAgent / systemd as
/// `cargo-crateshare guard-run`). Waits cleanly across rustup's remove-then-hardlink
/// replacement window and exits without touching files if uninstalled.
pub fn run_once(layout: &Layout) -> crate::Result<()> {
    run_once_with_wait(layout, PROXY_WAIT_ATTEMPTS, PROXY_WAIT_INTERVAL)
}

fn run_once_with_wait(
    layout: &Layout,
    max_attempts: usize,
    interval: Duration,
) -> crate::Result<()> {
    let launcher = layout.installed("crateshare-launcher");
    let target = layout.cargo();
    let proxy = layout.proxy();

    for attempt in 0..=max_attempts {
        // 先检查是否已卸载，避免在卸载后重建 guard.lock 目录
        if !sentinel_path(layout).is_file() || !launcher.is_file() {
            return Ok(());
        }
        let _lock = match lock_exclusive(layout) {
            Ok(l) => l,
            Err(_) => return Ok(()),
        };
        // 持锁后再次核对标记与 launcher，杜绝与 uninstall 竞态
        if !sentinel_path(layout).is_file() || !launcher.is_file() {
            return Ok(());
        }
        let Ok(launcher_bytes) = fs::read(&launcher) else {
            return Ok(());
        };
        match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // rustup 更新代理时会先 remove_file 再 hard_link：绝不在此空窗抢先放回
                // launcher，而是放锁等待完整代理出现；超时仍缺失则安全退出
                if attempt == max_attempts {
                    return Ok(());
                }
                drop(_lock);
                std::thread::sleep(interval);
                continue;
            }
            Err(_) => return Ok(()),
            Ok(meta) => {
                if meta.file_type().is_symlink() && !target.exists() {
                    if attempt == max_attempts {
                        return Ok(());
                    }
                    drop(_lock);
                    std::thread::sleep(interval);
                    continue;
                }
                let Ok(target_bytes) = fs::read(&target) else {
                    if attempt == max_attempts {
                        return Ok(());
                    }
                    drop(_lock);
                    std::thread::sleep(interval);
                    continue;
                };
                if target_bytes == launcher_bytes {
                    // 仍是我们的 launcher：零写操作退出，避免触发 WatchPaths 循环
                    return Ok(());
                }
                if target_bytes.is_empty() {
                    // 可能是非原子写入中间态，稍等重试
                    if attempt == max_attempts {
                        return Ok(());
                    }
                    drop(_lock);
                    std::thread::sleep(interval);
                    continue;
                }
                if is_crateshare_launcher_bytes(&target_bytes) {
                    // 旧版 crateshare-launcher：绝不能覆盖已保存的 rustup proxy，仅更新 launcher
                    restore_launcher(&layout.bin, &target, &launcher_bytes)?;
                    let _ = append_log(&layout.dir.join("guard.log"), &target);
                    return Ok(());
                }
                if !looks_like_rustup_proxy(&layout.bin, &target, &meta, &target_bytes) {
                    // 既不是 launcher 也不是 rustup 代理：不盲目覆盖用户自定义文件或破坏已存 proxy
                    return Ok(());
                }
                backup_proxy(&target, &proxy, &layout.bin, &meta, &target_bytes)?;
                restore_launcher(&layout.bin, &target, &launcher_bytes)?;
                let _ = append_log(&layout.dir.join("guard.log"), &target);
                return Ok(());
            }
        }
    }
    Ok(())
}

fn backup_proxy(
    target: &Path,
    proxy: &Path,
    bin_dir: &Path,
    meta: &fs::Metadata,
    target_bytes: &[u8],
) -> crate::Result<()> {
    if let Some(parent) = proxy.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create proxy dir: {e}"))?;
    }
    if meta.file_type().is_symlink() {
        let dest = fs::read_link(target).map_err(|e| format!("cannot read cargo symlink: {e}"))?;
        let abs = if dest.is_relative() {
            bin_dir.join(dest)
        } else {
            dest
        };
        let _ = fs::remove_file(proxy);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&abs, proxy)
            .map_err(|e| format!("cannot backup cargo symlink: {e}"))?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&abs, proxy)
            .map_err(|e| format!("cannot backup cargo symlink: {e}"))?;
        return Ok(());
    }
    let tmp = proxy.with_extension(format!("guard-tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    fs::write(&tmp, target_bytes).map_err(|e| format!("cannot stage proxy backup: {e}"))?;
    let _ = fs::set_permissions(&tmp, meta.permissions());
    if let Err(e) = fs::rename(&tmp, proxy) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot finalize proxy backup: {e}"));
    }
    Ok(())
}

fn restore_launcher(bin_dir: &Path, target: &Path, launcher_bytes: &[u8]) -> crate::Result<()> {
    let staged = bin_dir.join(format!(".crateshare-guard.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&staged);
    fs::write(&staged, launcher_bytes).map_err(|e| format!("cannot stage launcher: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot chmod staged launcher: {e}"))?;
    }
    if let Err(e) = fs::rename(&staged, target) {
        let _ = fs::remove_file(&staged);
        return Err(format!("cannot restore launcher: {e}"));
    }
    Ok(())
}

fn append_log(log: &Path, target: &Path) -> io::Result<()> {
    use std::io::Write;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut f = fs::OpenOptions::new().create(true).append(true).open(log)?;
    writeln!(
        f,
        "{now} restored crateshare launcher at {}",
        target.display()
    )
}

/// Whether `layout` targets the user's default `$HOME/.cargo` installation
/// rather than a temporary or custom `CARGO_HOME` (such as a test sandbox).
fn is_default_cargo_home(layout: &Layout) -> bool {
    let Some(home_dir) = home::home_dir() else {
        return false;
    };
    let expected = home_dir.join(".cargo").join("crateshare");
    if layout.dir == expected {
        return true;
    }
    match (fs::canonicalize(&layout.dir), fs::canonicalize(&expected)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(target_os = "macos")]
fn macos_plist_path() -> Option<PathBuf> {
    Some(
        home::home_dir()?
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{MACOS_LABEL}.plist")),
    )
}

#[cfg(target_os = "linux")]
fn systemd_unit_paths() -> Option<(PathBuf, PathBuf)> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(home::home_dir()?.join(".config")))?
        .join("systemd")
        .join("user");
    Some((
        base.join(format!("{SYSTEMD_UNIT}.path")),
        base.join(format!("{SYSTEMD_UNIT}.service")),
    ))
}

/// Installs the OS watcher guard on macOS/Linux unless skipped.
pub fn install(layout: &Layout, no_guard: bool) -> GuardOutcome {
    if no_guard {
        return GuardOutcome::Skipped("--no-guard");
    }
    if env::var_os("CRATESHARE_NO_GUARD").is_some_and(|v| v == "1") {
        return GuardOutcome::Skipped("CRATESHARE_NO_GUARD=1");
    }
    if env::var_os("CI").is_some() {
        return GuardOutcome::Skipped("CI");
    }
    if !is_default_cargo_home(layout) {
        return GuardOutcome::Skipped("non-default CARGO_HOME");
    }
    install_platform(layout)
}

#[cfg(target_os = "macos")]
fn install_platform(layout: &Layout) -> GuardOutcome {
    let Some(plist) = macos_plist_path() else {
        return GuardOutcome::Unavailable("cannot locate ~/Library/LaunchAgents".into());
    };
    if let Err(e) =
        fs::create_dir_all(&layout.dir).and_then(|()| fs::write(sentinel_path(layout), b"1\n"))
    {
        return GuardOutcome::Unavailable(format!("cannot create guard sentinel: {e}"));
    }
    let wanted = render_macos_plist(layout);
    // 每重写、重新登记一次，macOS 就当它是新的后台项目，弹一次「可在后台运行」的通知：更新只换了
    // 程序，登记没变又还在，就不动它
    if holds(&plist, &wanted) && macos_loaded() {
        return GuardOutcome::Installed(plist);
    }
    // 先卸载旧的注册，避免 launchctl bootstrap 因已加载返回错误
    unload_macos_plist(&plist);
    if let Some(parent) = plist.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return GuardOutcome::Unavailable(format!("cannot create LaunchAgents dir: {e}"));
        }
    }
    if let Err(e) = fs::write(&plist, wanted) {
        return GuardOutcome::Unavailable(format!("cannot write plist: {e}"));
    }
    let uid = unsafe { libc::geteuid() };
    let domain = format!("gui/{uid}");
    let loaded = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&plist)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
        || Command::new("launchctl")
            .args(["load", "-w"])
            .arg(&plist)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    if loaded {
        GuardOutcome::Installed(plist)
    } else {
        let _ = fs::remove_file(&plist);
        let _ = fs::remove_file(sentinel_path(layout));
        GuardOutcome::Unavailable("launchctl could not load the LaunchAgent".into())
    }
}

#[cfg(target_os = "linux")]
fn install_platform(layout: &Layout) -> GuardOutcome {
    let Some((path_unit, service_unit)) = systemd_unit_paths() else {
        return GuardOutcome::Unavailable("cannot locate systemd user unit dir".into());
    };
    // 静默探测 systemd 用户管理器，不把环境变量泄漏到安装输出
    let has_systemd = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_systemd {
        return GuardOutcome::Unavailable("systemd user session not available".into());
    }
    if let Err(e) =
        fs::create_dir_all(&layout.dir).and_then(|()| fs::write(sentinel_path(layout), b"1\n"))
    {
        return GuardOutcome::Unavailable(format!("cannot create guard sentinel: {e}"));
    }
    if let Some(parent) = path_unit.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return GuardOutcome::Unavailable(format!("cannot create systemd user dir: {e}"));
        }
    }
    let (path_body, service_body) = render_systemd_units(layout);
    if let Err(e) =
        fs::write(&path_unit, path_body).and_then(|()| fs::write(&service_unit, service_body))
    {
        return GuardOutcome::Unavailable(format!("cannot write systemd units: {e}"));
    }
    let ok = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
        && Command::new("systemctl")
            .args(["--user", "enable", "--now", &format!("{SYSTEMD_UNIT}.path")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    if ok {
        GuardOutcome::Installed(path_unit)
    } else {
        let _ = fs::remove_file(&path_unit);
        let _ = fs::remove_file(&service_unit);
        let _ = fs::remove_file(sentinel_path(layout));
        GuardOutcome::Unavailable("systemctl --user could not enable the guard unit".into())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn install_platform(_layout: &Layout) -> GuardOutcome {
    GuardOutcome::Skipped("unsupported platform")
}

/// Whether the file at `path` holds `text`.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn holds(path: &Path, text: &str) -> bool {
    fs::read(path).is_ok_and(|found| found == text.as_bytes())
}

/// Whether launchd has the guard loaded in this login session.
#[cfg(target_os = "macos")]
fn macos_loaded() -> bool {
    // SAFETY: a libc call without arguments, which cannot fail.
    let uid = unsafe { libc::geteuid() };
    Command::new("launchctl")
        .args(["print", &format!("gui/{uid}/{MACOS_LABEL}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "macos")]
fn unload_macos_plist(plist: &Path) {
    let uid = unsafe { libc::geteuid() };
    let target = format!("gui/{uid}/{MACOS_LABEL}");
    let _ = Command::new("launchctl")
        .args(["bootout", &target])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("launchctl")
        .arg("unload")
        .arg(plist)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Locks held throughout `uninstall` in strict drop order: `guard.lock` is
/// released before `lifecycle.lock`.
pub struct UninstallLocks {
    _guard: fs::File,
    _lifecycle: fs::File,
}

/// Serializes `uninstall` against concurrent `install`/`uninstall` via
/// `lifecycle.lock`, stops the OS watcher guard while NOT holding `guard.lock`
/// (avoiding deadlock with an in-flight `guard-run` waiting on `guard.lock`),
/// and then acquires `guard.lock` for the remainder of `uninstall`. Fails fast
/// if either lock cannot be acquired, and preserves both stable lock files on
/// disk so concurrent waiters never split onto different inodes.
pub fn remove_and_lock(layout: &Layout) -> io::Result<UninstallLocks> {
    // 1. 先持外层 lifecycle.lock，彻底串行化并发 install / uninstall（guard-run 不碰此锁）
    let lifecycle = lock_lifecycle(layout)?;
    // 2. 移除守护启用标记：后续或刚唤醒的 guard-run 会立即退出
    let _ = fs::remove_file(sentinel_path(layout));
    // 3. 在未持 guard.lock 时停服卸载 OS 监视单元，避免与在途 guard-run 死锁
    remove_platform(layout);
    // 4. 阻塞获取 guard.lock 并保持持有直到 uninstall 恢复代理并删完程序与空目录
    let guard = lock_exclusive(layout)?;
    let _ = fs::remove_file(layout.dir.join("guard.sh"));
    let _ = fs::remove_file(layout.dir.join("guard.log"));
    Ok(UninstallLocks {
        _guard: guard,
        _lifecycle: lifecycle,
    })
}

#[cfg(target_os = "macos")]
fn remove_platform(layout: &Layout) {
    let Some(plist) = macos_plist_path() else {
        return;
    };
    if !plist.exists() {
        return;
    }
    // 仅清理指向当前安装目录的 plist，避免影响别的 CARGO_HOME
    let tool = xml_escape(&layout.installed("cargo-crateshare").to_string_lossy());
    let legacy = xml_escape(&layout.dir.join("guard.sh").to_string_lossy());
    if fs::read_to_string(&plist).is_ok_and(|text| text.contains(&tool) || text.contains(&legacy)) {
        unload_macos_plist(&plist);
        let _ = fs::remove_file(&plist);
    }
}

#[cfg(target_os = "linux")]
fn remove_platform(layout: &Layout) {
    let Some((path_unit, service_unit)) = systemd_unit_paths() else {
        return;
    };
    if !path_unit.exists() && !service_unit.exists() {
        return;
    }
    let tool = systemd_escape_arg(&layout.installed("cargo-crateshare").to_string_lossy());
    let legacy = systemd_escape_arg(&layout.dir.join("guard.sh").to_string_lossy());
    if fs::read_to_string(&service_unit)
        .is_ok_and(|text| text.contains(&tool) || text.contains(&legacy))
    {
        let _ = Command::new("systemctl")
            .args([
                "--user",
                "disable",
                "--now",
                &format!("{SYSTEMD_UNIT}.path"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // 同步停止并等待任何已在途执行的 oneshot service 完整退出
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &format!("{SYSTEMD_UNIT}.service")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_file(&path_unit);
        let _ = fs::remove_file(&service_unit);
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn remove_platform(_layout: &Layout) {}

/// Inspects whether the OS guard is currently installed for `layout`.
pub fn status(layout: &Layout) -> GuardStatus {
    status_platform(layout)
}

#[cfg(target_os = "macos")]
fn status_platform(layout: &Layout) -> GuardStatus {
    let Some(plist) = macos_plist_path() else {
        return GuardStatus::Inactive;
    };
    let tool = xml_escape(&layout.installed("cargo-crateshare").to_string_lossy());
    if sentinel_path(layout).is_file()
        && fs::read_to_string(&plist).is_ok_and(|text| text.contains(&tool))
    {
        GuardStatus::Active(plist)
    } else {
        GuardStatus::Inactive
    }
}

#[cfg(target_os = "linux")]
fn status_platform(layout: &Layout) -> GuardStatus {
    let Some((path_unit, service_unit)) = systemd_unit_paths() else {
        return GuardStatus::Inactive;
    };
    let tool = systemd_escape_arg(&layout.installed("cargo-crateshare").to_string_lossy());
    if sentinel_path(layout).is_file()
        && path_unit.is_file()
        && fs::read_to_string(&service_unit).is_ok_and(|text| text.contains(&tool))
    {
        GuardStatus::Active(path_unit)
    } else {
        GuardStatus::Inactive
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn status_platform(_layout: &Layout) -> GuardStatus {
    GuardStatus::Unsupported
}

// 守护只在 macOS 和 Linux 上装，测的也只是这两种的渲染
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_and_systemd_paths_with_specifiers_and_env() {
        assert_eq!(xml_escape("a&b<c>\"'"), "a&amp;b&lt;c&gt;&quot;&apos;");
        assert_eq!(
            systemd_escape_path("/home/%u/${USER}/cargo/bin"),
            "/home/%%u/${USER}/cargo/bin"
        );
        assert_eq!(
            systemd_escape_arg("/home/%u/${USER}/\"cargo\"/bin"),
            "\"/home/%%u/$${USER}/\\\"cargo\\\"/bin\""
        );
    }

    #[test]
    fn renders_plist_and_systemd_units() {
        let layout = Layout {
            bin: PathBuf::from("/Users/%u/${USER}/my & cargo/bin"),
            dir: PathBuf::from("/Users/%u/${USER}/my & cargo/crateshare"),
        };
        let plist = render_macos_plist(&layout);
        assert!(plist.contains("<string>com.github.crateshare.guard</string>"));
        assert!(plist.contains("my &amp; cargo/bin"));
        assert!(plist.contains("my &amp; cargo/crateshare/bin/cargo-crateshare"));
        assert!(plist.contains("<string>guard-run</string>"));
        // 同一个安装位置每次写出的都一样：更新时凭它认出登记没变
        assert_eq!(plist, render_macos_plist(&layout));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("guard.plist");
        assert!(!holds(&file, &plist));
        fs::write(&file, &plist).unwrap();
        assert!(holds(&file, &plist));
        fs::write(&file, plist.replace("guard-run", "other")).unwrap();
        assert!(!holds(&file, &plist));

        let (p_unit, s_unit) = render_systemd_units(&layout);
        assert!(p_unit.contains("PathChanged=/Users/%%u/${USER}/my & cargo/bin"));
        assert!(s_unit.contains(
            "ExecStart=\"/Users/%%u/$${USER}/my & cargo/crateshare/bin/cargo-crateshare\" guard-run"
        ));
    }

    #[test]
    fn guard_run_restores_replaced_launcher_idempotently_and_respects_uninstall() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home with 'quote'");
        let layout = Layout {
            bin: home.join("bin"),
            dir: home.join("crateshare"),
        };
        fs::create_dir_all(&layout.bin).unwrap();
        fs::create_dir_all(layout.dir.join("bin")).unwrap();
        fs::write(sentinel_path(&layout), b"1\n").unwrap();

        let mut launcher_bytes = b"#!/bin/sh\necho crateshare-launcher\n".to_vec();
        launcher_bytes.extend_from_slice(crate::common::LAUNCHER_MARKER);
        let rustup_bytes = b"#!/bin/sh\necho new-rustup-proxy\n";
        fs::write(layout.installed("crateshare-launcher"), &launcher_bytes).unwrap();
        // 放置真实的 rustup 本体，验证硬链接/内容一致才允许覆盖备份 proxy
        let rustup_bin = layout.bin.join(exe("rustup"));
        fs::write(&rustup_bin, rustup_bytes).unwrap();
        fs::hard_link(&rustup_bin, layout.cargo()).unwrap();

        // 1. 首次运行验证 cargo 与 rustup 为同一实体后，备份新 proxy 并恢复 launcher
        run_once_with_wait(&layout, 2, Duration::from_millis(10)).unwrap();
        assert_eq!(fs::read(layout.cargo()).unwrap(), launcher_bytes);
        assert_eq!(fs::read(layout.proxy()).unwrap(), rustup_bytes);
        let log = fs::read_to_string(layout.dir.join("guard.log")).unwrap();
        assert_eq!(log.lines().count(), 1);

        // 2. 二次运行幂等退出，不写文件不追加日志
        run_once_with_wait(&layout, 2, Duration::from_millis(10)).unwrap();
        let log2 = fs::read_to_string(layout.dir.join("guard.log")).unwrap();
        assert_eq!(log2.lines().count(), 1);

        // 3. 真实旧版 launcher（不含新版标记，却含 "rustup" 和 "RUSTUP_HOME" 字串）：
        //    绝不能被误认为 rustup 代理而覆盖已保存的 proxy
        let real_legacy_launcher = b"legacy binary referencing rustup and RUSTUP_HOME";
        fs::write(layout.cargo(), real_legacy_launcher).unwrap();
        run_once_with_wait(&layout, 2, Duration::from_millis(10)).unwrap();
        assert_eq!(
            fs::read(layout.proxy()).unwrap(),
            rustup_bytes,
            "legacy launcher containing rustup strings must never overwrite backed-up proxy"
        );

        // 4. 带新版标记的旧版 launcher：更新为新 launcher 但绝不覆盖已保存的 rustup proxy
        let mut old_launcher = b"#!/bin/sh\necho old-launcher\n".to_vec();
        old_launcher.extend_from_slice(crate::common::LAUNCHER_MARKER);
        fs::write(layout.cargo(), &old_launcher).unwrap();
        run_once_with_wait(&layout, 2, Duration::from_millis(10)).unwrap();
        assert_eq!(fs::read(layout.cargo()).unwrap(), launcher_bytes);
        assert_eq!(
            fs::read(layout.proxy()).unwrap(),
            rustup_bytes,
            "old launcher must never overwrite the backed-up rustup proxy"
        );

        // 5. 卸载中移除了 sentinel 后，即使 bin/cargo 是 proxy 也绝不覆写回去
        fs::remove_file(sentinel_path(&layout)).unwrap();
        fs::write(layout.cargo(), rustup_bytes).unwrap();
        run_once_with_wait(&layout, 2, Duration::from_millis(10)).unwrap();
        assert_eq!(fs::read(layout.cargo()).unwrap(), rustup_bytes);
    }

    #[test]
    fn guard_run_waits_for_rustup_hardlink_window_instead_of_racing() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout {
            bin: tmp.path().join("bin"),
            dir: tmp.path().join("crateshare"),
        };
        fs::create_dir_all(&layout.bin).unwrap();
        fs::create_dir_all(layout.dir.join("bin")).unwrap();
        fs::write(sentinel_path(&layout), b"1\n").unwrap();

        let mut launcher_bytes = b"launcher-binary".to_vec();
        launcher_bytes.extend_from_slice(crate::common::LAUNCHER_MARKER);
        let rustup_bytes = b"rustup-1.29-proxy";
        fs::write(layout.installed("crateshare-launcher"), &launcher_bytes).unwrap();
        let rustup_bin = layout.bin.join(exe("rustup"));
        fs::write(&rustup_bin, rustup_bytes).unwrap();

        // 1. 若 bin/cargo 持续不存在，等待超时后安全退出，绝不凭空放入 launcher
        run_once_with_wait(&layout, 2, Duration::from_millis(10)).unwrap();
        assert!(!layout.cargo().exists());

        // 2. 模拟 rustup 先 remove_file、120ms 后再 hard_link 新代理：guard 必须等到完整代理
        //    出现后再备份并换回 launcher
        let target = layout.cargo();
        let rustup_for_thread = rustup_bin.clone();
        let producer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            // 若 guard 在空窗期抢先创建了 target，这里就会冲突暴露出来
            assert!(
                !target.exists(),
                "guard must not race ahead of rustup proxy creation"
            );
            fs::hard_link(&rustup_for_thread, &target).unwrap();
        });
        run_once_with_wait(&layout, 30, Duration::from_millis(25)).unwrap();
        producer.join().unwrap();
        assert_eq!(fs::read(layout.cargo()).unwrap(), launcher_bytes);
        assert_eq!(fs::read(layout.proxy()).unwrap(), rustup_bytes);
    }
}
