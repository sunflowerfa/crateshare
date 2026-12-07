//! `cargo rust warm <build-dir>`: compiles again, in the background, the
//! units a build there restored, for their incremental caches (see
//! [`cargo_rust_store::warm`]). Cargo starts it after such a build.
//!
//! One runs at a time per build directory, and takes the units listed while
//! it runs too. Each unit is compiled holding the lock Cargo holds while it
//! builds, with its restored outputs moved aside and put back after, so
//! builds never see what this rustc writes; a journal lets the next build,
//! or the next `warm`, put them back if this one is killed. A unit whose
//! outputs changed since it was restored was compiled again by a build,
//! with its cache, and is skipped.
//!
//! A build about to start leaves `warm.stop` (see the launcher). A stop
//! left after this `warm` started makes it give up the unit being compiled
//! (with every process rustc started, on Unix), put its outputs back and
//! end; what is left is warmed after that build. It waits a moment before
//! the first unit, so that a build run right after the one that started it
//! takes the lock first.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

use cargo_rust_store::warm::{ASIDE, Journal, WarmUnit, aside_name, listed};

use crate::Result;

/// Set by Cargo for rustc to share its job slots; this rustc runs alone.
const JOBSERVER_ENV: &[&str] = &["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];

/// How long to leave builds run right after the one that started `warm`.
const GRACE: Duration = Duration::from_secs(2);

/// What happened to one unit.
enum Done {
    Warmed,
    Skipped,
    /// A build is starting: the unit is to be warmed later.
    Stopped,
}

/// A stop asked by builds started after this `warm`.
struct Stop {
    file: PathBuf,
    since: SystemTime,
}

impl Stop {
    fn asked(&self) -> bool {
        fs::metadata(&self.file)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t >= self.since)
    }

    /// Waits `d`; `true` when a stop is asked meanwhile.
    fn wait(&self, d: Duration) -> bool {
        let step = Duration::from_millis(100);
        let mut waited = Duration::ZERO;
        while waited < d {
            if self.asked() {
                return true;
            }
            std::thread::sleep(step);
            waited += step;
        }
        self.asked()
    }
}

pub fn warm(build: &Path) -> Result<()> {
    // Windows 上被强杀的 warm 不会让 rustc 拿着锁：不预热，也不重放旧清单
    if cfg!(not(unix)) {
        return Ok(());
    }
    let since = SystemTime::now();
    let dir = build.join("cargo-rust");
    let queue = dir.join("warm");
    let stop = Stop {
        file: dir.join("warm.stop"),
        since,
    };
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("warm.lock"))
        .map_err(|e| e.to_string())?;
    if lock.try_lock().is_err() {
        // 已经有一个在预热这个构建目录，新列出的单元它会接着做
        return Ok(());
    }
    // 启动之前留下的停止标记只看修改时间就不算数，不删：删的同时构建可能正好写了新的
    crate::gc::lower_priority();
    let journal = dir.join("warm-journal");
    recover(&journal);
    if stop.wait(GRACE) {
        return Ok(());
    }
    loop {
        let files = listed(&queue);
        if files.is_empty() || !build.is_dir() {
            break;
        }
        for file in files {
            // 先改名占下：构建同时重新列出同一个单元时，新的那份留到下一轮
            let taken = file.with_extension("taken");
            if fs::rename(&file, &taken).is_err() {
                continue;
            }
            let done = match WarmUnit::read(&taken) {
                Some(unit) => warm_unit(&unit, &journal, &stop),
                None => Done::Skipped,
            };
            if let Done::Stopped = done {
                // 放回清单，下次接着做；构建期间又列出了新的就用新的
                if !file.exists() {
                    let _ = fs::rename(&taken, &file);
                }
                let _ = fs::remove_file(&taken);
                return Ok(());
            }
            let _ = fs::remove_file(&taken);
        }
    }
    Ok(())
}

fn warm_unit(unit: &WarmUnit, journal_path: &Path, stop: &Stop) -> Done {
    let Some(out_dir) = unit.out_dir() else {
        return Done::Skipped;
    };
    let Ok(build_lock) = fs::OpenOptions::new().write(true).open(&unit.lock) else {
        return Done::Skipped;
    };
    // 等正在进行的构建结束
    while build_lock.try_lock().is_err() {
        if stop.wait(Duration::from_millis(200)) {
            return Done::Stopped;
        }
    }
    if stop.asked() {
        return Done::Stopped;
    }
    // 拿到锁之后再核一次：构建刚重编过它，就已经有缓存了；还有没放回的就先不动
    if !unit.unchanged() || journal_path.exists() {
        return Done::Skipped;
    }
    let Some(names) = files_in(&out_dir) else {
        return Done::Skipped;
    };
    let journal = Journal {
        lock: unit.lock.clone(),
        out_dir: out_dir.clone(),
        names,
    };
    if journal.write(journal_path).is_err() {
        return Done::Skipped;
    }
    for name in &journal.names {
        if fs::rename(out_dir.join(name), out_dir.join(aside_name(name))).is_err() {
            journal.recover(journal_path);
            return Done::Skipped;
        }
    }
    let done = match run(unit, stop, &build_lock) {
        Ran::NotRun => Done::Skipped,
        Ran::Finished => Done::Warmed,
        Ran::Stopped => Done::Stopped,
        // 不能确定 rustc 起的进程都退出了：不放回，留给之后拿到锁的构建。
        // 它们继承了锁，没退出之前谁也拿不到
        Ran::Unsure => return Done::Stopped,
    };
    // 放不回去就留着日志，下一次构建开始前接着放
    journal.recover(journal_path);
    drop(build_lock);
    done
}

/// How a rustc run by `warm` ended.
enum Ran {
    /// It could not be run as it must; nothing was written.
    NotRun,
    Finished,
    /// Stopped for a build; it and every process it started are gone.
    Stopped,
    /// Stopped for a build, but processes it started may still write.
    Unsure,
}

/// Runs rustc. It inherits the lock of the build directory: if `warm` is
/// killed, the lock is held until rustc and what it started end too, and
/// only then can a build put the outputs back.
fn run(unit: &WarmUnit, stop: &Stop, build_lock: &fs::File) -> Ran {
    let mut rustc = Command::new(&unit.program);
    rustc.args(&unit.args);
    for name in JOBSERVER_ENV {
        rustc.env_remove(name);
    }
    for (name, value) in &unit.env {
        match value {
            Some(v) => rustc.env(name, v),
            None => rustc.env_remove(name),
        };
    }
    if let Some(cwd) = &unit.cwd {
        rustc.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        // 自成一个进程组：叫停时连同它起的链接器一起停下
        use std::os::unix::process::CommandExt;
        rustc.process_group(0);
        if inherit(build_lock).is_err() {
            return Ran::NotRun;
        }
    }
    #[cfg(not(unix))]
    let _ = build_lock;
    let Ok(mut child) = rustc
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Ran::NotRun;
    };
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ran::Finished,
            Ok(None) => {}
            Err(_) => return Ran::Unsure,
        }
        if stop.wait(Duration::from_millis(100)) {
            return stop_all(&mut child);
        }
    }
}

/// Lets the processes started from now on keep `file` open, and so the
/// lock on it.
#[cfg(unix)]
fn inherit(file: &fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: libc calls on a descriptor this process owns.
    let done = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == 0
    };
    if done {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Stops rustc and what it started: [`Ran::Stopped`] once the whole
/// process group is known to be gone.
#[cfg(unix)]
fn stop_all(child: &mut Child) -> Ran {
    let _ = child.kill();
    let Ok(group) = i32::try_from(child.id()) else {
        return Ran::Unsure;
    };
    // SAFETY: libc calls signalling the process group made for rustc.
    unsafe {
        libc::killpg(group, libc::SIGKILL);
    }
    if child.wait().is_err() {
        return Ran::Unsure;
    }
    // 等整组都退出：链接器这类子进程退出前还拿着输出文件
    for _ in 0..100 {
        // SAFETY: as above; signal 0 only checks the group exists.
        if unsafe { libc::killpg(group, 0) } != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return Ran::Stopped;
            }
            return Ran::Unsure;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ran::Unsure
}

#[cfg(not(unix))]
fn stop_all(child: &mut Child) -> Ran {
    match child.wait() {
        Ok(_) => Ran::Stopped,
        Err(_) => Ran::Unsure,
    }
}

/// The regular files in `dir`, none of them moved aside.
fn files_in(dir: &Path) -> Option<Vec<std::ffi::OsString>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(ASIDE) {
            // 上次中断留下的：等恢复了再说
            return None;
        }
        names.push(name);
    }
    Some(names)
}

/// Puts back what a `warm` that ended unexpectedly left aside, holding the
/// lock it held. The journal is read again once the lock is held: a build
/// may have put the outputs back, and compiled the unit, meanwhile.
fn recover(path: &Path) {
    let Some(first) = Journal::read(path) else {
        return;
    };
    let Ok(build_lock) = fs::OpenOptions::new().write(true).open(&first.lock) else {
        return;
    };
    if build_lock.lock().is_err() {
        return;
    }
    if let Some(journal) = Journal::read(path).filter(|j| j.lock == first.lock) {
        journal.recover(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_left_aside_is_not_warmed_again() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("liba.rlib"), b"").unwrap();
        fs::write(dir.path().join(format!("liba.rmeta{ASIDE}")), b"").unwrap();
        assert!(files_in(dir.path()).is_none());
    }

    #[test]
    fn only_stops_left_after_the_start_count() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("warm.stop");
        fs::write(&file, b"").unwrap();
        let old = filetime::FileTime::from_unix_time(1_000_000, 0);
        filetime::set_file_mtime(&file, old).unwrap();
        let stop = Stop {
            file: file.clone(),
            since: SystemTime::now() - Duration::from_secs(1),
        };
        assert!(!stop.asked());
        fs::write(&file, b"").unwrap();
        assert!(stop.asked());
    }
}
