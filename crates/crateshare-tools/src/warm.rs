//! `cargo crateshare warm <build-dir>`: compiles again, in the background, the
//! units a build there restored, for their incremental caches (see
//! [`crateshare_store::warm`]). Cargo starts it after such a build.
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
//! (with every process rustc started), put its outputs back and
//! end; what is left is warmed after that build. It waits a moment before
//! the first unit, so that a build run right after the one that started it
//! takes the lock first.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

use crateshare_store::warm::{ASIDE, Journal, WarmUnit, aside_name, listed};

use crate::Result;

/// Set by Cargo for rustc to share its job slots; this rustc runs alone.
const JOBSERVER_ENV: &[&str] = &["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];

/// Makes rustc print its log, which nobody reads here; the compile after one
/// that wrote an incremental cache with it set panics once as it ends.
const RUSTC_LOG: &str = "RUSTC_LOG";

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

/// Warms the units listed in `build`; with the store they were restored
/// from, `store`, the objects of their caches that other build directories
/// using it hold the same are made clones of theirs.
pub fn warm(build: &Path, store: Option<&Path>) -> Result<()> {
    // warm 被强杀时，它起的进程不能在锁放开后接着写：Unix 上它们继承锁，Windows 上
    // warm 进自己的作业对象、它们随 warm 一起结束；做不到就不预热，也不重放旧清单
    #[cfg(windows)]
    if crate::winjob::enter().is_err() {
        return Ok(());
    }
    if cfg!(not(any(unix, windows))) {
        return Ok(());
    }
    let since = SystemTime::now();
    let dir = build.join("crateshare");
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
                Some(unit) => warm_unit(&unit, &journal, &stop, build, store, since),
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

fn warm_unit(
    unit: &WarmUnit,
    journal_path: &Path,
    stop: &Stop,
    build: &Path,
    store: Option<&Path>,
    since: SystemTime,
) -> Done {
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
    // 无论是否传入 --store，都直接从任务本身的 -C incremental 路径判定是否落入
    // shared-incremental 桶，强制持有外部共享租约并经 pre_exec 继承给 rustc 子进程
    let _shared_lease = if let Some(inc_dir) = incremental_dir(&unit.args) {
        let mentions_shared = inc_dir
            .components()
            .any(|c| c.as_os_str() == std::ffi::OsStr::new(crateshare_store::incremental::SHARED))
            || store.is_some_and(|s| {
                inc_dir.starts_with(s.join(crateshare_store::incremental::SHARED))
            });
        if mentions_shared {
            let Some(owner_store) = crateshare_store::incremental::shared_store_root_of(&inc_dir)
            else {
                return Done::Skipped;
            };
            match crateshare_store::incremental::lock_shared_bucket_shared(&owner_store, &inc_dir) {
                Ok(lease) => Some(lease),
                Err(_) => return Done::Skipped,
            }
        } else {
            None
        }
    } else {
        None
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
    let witness = journal_path.with_file_name("warm.witness");
    let ran = run(unit, stop, &build_lock, &witness, _shared_lease.as_ref());
    // rustc 跑过就可能写了缓存（链接前就写好了，叫停也一样）：说不清的单元的保护期从这时
    // 算，被叫停、过了几天才续上的也盖住。拿着构建锁做，和构建取锁的先后一样
    if !matches!(ran, Ran::NotRun) {
        refresh_unknown(build);
    }
    let done = match ran {
        Ran::NotRun => Done::Skipped,
        Ran::Finished => Done::Warmed,
        Ran::Stopped => Done::Stopped,
        // 不能确定 rustc 起的进程都退出了：不放回，留给之后拿到锁的构建。
        // 它们继承了锁，没退出之前谁也拿不到
        Ran::Unsure => return Done::Stopped,
    };
    // 放不回去就留着日志，下一次构建开始前接着放
    journal.recover(journal_path);
    if let (Done::Warmed, Some(store)) = (&done, store) {
        share_objects(unit, build, store, since);
    }
    drop(build_lock);
    done
}

/// [`crateshare_store::incremental::refresh_unknown`] now, holding the lock
/// builds hold to write it. Neither that lock nor its directory is made: a
/// build directory just cleaned is left so.
fn refresh_unknown(build: &Path) {
    let Ok(lock) = fs::OpenOptions::new()
        .write(true)
        .open(build.join("crateshare/units.lock"))
    else {
        return;
    };
    if lock.lock().is_ok() {
        let _ = crateshare_store::incremental::refresh_unknown(
            build,
            crateshare_store::incremental::now(),
        );
    }
}

/// Makes the objects of the incremental cache rustc just wrote for `unit`
/// clones of the same objects in the caches of the other build directories
/// registered in `store`: about half of a cache, the rest (its dependency
/// graph and query results) naming this checkout. Each is compared whole,
/// then its clone compared again, then renamed in place: a rustc reading the
/// cache meanwhile reads either file, the same.
fn share_objects(unit: &WarmUnit, build: &Path, store: &Path, since: SystemTime) {
    let Some(cache) = incremental_dir(&unit.args) else {
        return;
    };
    let Some(crate_name) = arg_after(&unit.args, "--crate-name") else {
        return;
    };
    let Ok(rel) = cache.strip_prefix(build) else {
        return;
    };
    let others: Vec<PathBuf> = fs::read_dir(store.join("checkouts"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|f| crateshare_store::CheckoutUse::read(&f.path()))
        .map(|u| PathBuf::from(u.build_dir))
        .filter(|b| b != build && b.is_dir())
        .collect();
    let Ok(crates) = fs::read_dir(&cache) else {
        return;
    };
    for dir in crates.flatten() {
        let name = dir.file_name();
        if !name
            .to_string_lossy()
            .starts_with(&format!("{crate_name}-"))
        {
            continue;
        }
        // 这次刚写的会话目录才是预热出来的
        let Some(ours) = session_dir(&dir.path()).filter(|(_, t)| *t >= since) else {
            continue;
        };
        for other in &others {
            let Some((theirs, _)) = session_dir(&other.join(rel).join(&name)) else {
                continue;
            };
            clone_same_objects(&ours.0, &theirs);
        }
    }
}

/// `-C incremental=<dir>` of a rustc invocation.
fn incremental_dir(args: &[String]) -> Option<PathBuf> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let value = match a.as_str() {
            "-C" | "--codegen" => it.next().map(String::as_str),
            a => a.strip_prefix("-C"),
        };
        if let Some(dir) = value.and_then(|v| v.strip_prefix("incremental=")) {
            return Some(PathBuf::from(dir));
        }
    }
    None
}

fn arg_after<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).map(String::as_str)
}

/// The newest finished session of an incremental cache of a crate, and
/// when it was written.
fn session_dir(crate_dir: &Path) -> Option<(PathBuf, SystemTime)> {
    fs::read_dir(crate_dir)
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            // 还在写的会话以 -working 结尾
            n.starts_with("s-") && !n.ends_with("-working") && e.path().is_dir()
        })
        .filter_map(|e| Some((e.path(), e.metadata().ok()?.modified().ok()?)))
        .max_by_key(|(_, t)| *t)
}

fn clone_same_objects(ours: &Path, theirs: &Path) {
    let Ok(files) = fs::read_dir(ours) else {
        return;
    };
    for file in files.flatten() {
        let path = file.path();
        if path.extension().is_none_or(|e| e != "o") {
            continue;
        }
        let other = theirs.join(file.file_name());
        let same_size = match (fs::metadata(&path), fs::metadata(&other)) {
            (Ok(a), Ok(b)) => a.len() == b.len() && a.ino_or_none() != b.ino_or_none(),
            _ => false,
        };
        if !same_size {
            continue;
        }
        let Ok(key) = crateshare_store::hash_file(&path) else {
            continue;
        };
        if crateshare_store::hash_file(&other).ok() != Some(key) {
            continue;
        }
        let tmp = path.with_extension("o.crateshare-tmp");
        let _ = fs::remove_file(&tmp);
        // 复制出来再核一次：那边的文件可能刚好被换掉
        let cloned = fs::copy(&other, &tmp).is_ok()
            && crateshare_store::hash_file(&tmp).ok() == Some(key)
            && fs::rename(&tmp, &path).is_ok();
        if !cloned {
            let _ = fs::remove_file(&tmp);
        }
    }
}

/// The inode of a file where there are inodes, to skip a file that already
/// is the other.
trait InoOrNone {
    fn ino_or_none(&self) -> Option<u64>;
}

impl InoOrNone for fs::Metadata {
    #[cfg(unix)]
    fn ino_or_none(&self) -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        Some(self.ino())
    }

    #[cfg(not(unix))]
    fn ino_or_none(&self) -> Option<u64> {
        None
    }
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

/// The rustc of `unit` as Cargo ran it, less what was for that build alone.
fn command(unit: &WarmUnit) -> Command {
    let mut rustc = Command::new(&unit.program);
    rustc.args(&unit.args);
    for name in JOBSERVER_ENV.iter().chain([&RUSTC_LOG]) {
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
    rustc
}

/// Runs rustc. It inherits the lock of the build directory: if `warm` is
/// killed, the lock is held until rustc and what it started end too, and
/// only then can a build put the outputs back. It also inherits, alone, a
/// lock on `witness`, which tells when every process it started is gone,
/// without naming them by process or group ids that may be used again. On
/// Windows, where locks are not inherited, rustc and what it started are in
/// the job object of `warm` instead (see `winjob`): they end with it.
fn run(
    unit: &WarmUnit,
    stop: &Stop,
    build_lock: &fs::File,
    witness: &Path,
    shared_lease: Option<&crateshare_store::incremental::SharedIncLease>,
) -> Ran {
    let mut rustc = command(unit);
    #[cfg(unix)]
    {
        // 自成一个进程组：叫停时连同它起的链接器一起停下
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt;
        rustc.process_group(0);
        if inherit(build_lock).is_err() {
            return Ran::NotRun;
        }
        if let Some(lease) = shared_lease {
            let Ok(fds) = lease.try_clone_fds() else {
                return Ran::NotRun;
            };
            // 由 Command 的 pre_exec 闭包直接持有 Arc<OwnedFd> 直到子进程启动完毕
            // SAFETY: async-signal-safe fcntl(F_SETFD, 0) in child only so rustc inherits
            // the shared incremental lease even if warm is killed.
            unsafe {
                rustc.pre_exec(move || {
                    for fd in &fds {
                        if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (build_lock, shared_lease);
    // 见证锁：新开一份只给子进程继承，父进程这边启动后就关掉；
    // 之后另开一份能锁上，就说明 rustc 起的进程全都退出了
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(witness);
    let Ok(held) = held else {
        return Ran::NotRun;
    };
    if held.try_lock().is_err() {
        return Ran::NotRun;
    }
    #[cfg(unix)]
    if inherit(&held).is_err() {
        return Ran::NotRun;
    }
    let spawned = rustc
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    drop(held);
    let Ok(mut child) = spawned else {
        return Ran::NotRun;
    };
    loop {
        match child.try_wait() {
            // rustc 自己退出了（也可能是异常退出），已经回收：不再按组号发信号，
            // 只等它起的进程都退出
            Ok(Some(_)) => {
                return if all_gone(witness) {
                    Ran::Finished
                } else {
                    Ran::Unsure
                };
            }
            Ok(None) => {}
            Err(_) => return Ran::Unsure,
        }
        if stop.wait(Duration::from_millis(100)) {
            return end_group(&mut child, witness);
        }
    }
}

/// Whether every process rustc started is gone, waiting up to five seconds:
/// whether the lock on `witness` they inherited can be taken.
#[cfg(not(windows))]
fn all_gone(witness: &Path) -> bool {
    for _ in 0..100 {
        let free = fs::OpenOptions::new()
            .write(true)
            .open(witness)
            .is_ok_and(|f| f.try_lock().is_ok());
        if free {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Whether every process rustc started is gone, waiting up to five seconds:
/// whether `warm` is alone in its job object.
#[cfg(windows)]
fn all_gone(_witness: &Path) -> bool {
    crate::winjob::others_gone(Duration::from_secs(5))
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

/// Stops rustc and what it started: [`Ran::Stopped`] once they are known
/// to be gone, see [`all_gone`].
#[cfg(unix)]
fn end_group(child: &mut Child, witness: &Path) -> Ran {
    // 还没回收 rustc：它的进程号和组号都还占着，发信号不会落到别的进程上
    let _ = child.kill();
    if let Ok(group) = i32::try_from(child.id()) {
        // SAFETY: a libc call signalling the process group made for rustc,
        // whose leader is not reaped yet.
        unsafe {
            libc::killpg(group, libc::SIGKILL);
        }
    }
    if child.wait().is_err() || !all_gone(witness) {
        return Ran::Unsure;
    }
    Ran::Stopped
}

/// Stops rustc and what it started, every process in the job object of
/// `warm` but `warm`: [`Ran::Stopped`] once they are gone.
#[cfg(windows)]
fn end_group(child: &mut Child, _witness: &Path) -> Ran {
    let gone = crate::winjob::end_others(Duration::from_secs(5));
    if child.wait().is_err() || !gone {
        return Ran::Unsure;
    }
    Ran::Stopped
}

#[cfg(not(any(unix, windows)))]
fn end_group(child: &mut Child, _witness: &Path) -> Ran {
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
    let Ok(Some(first)) = Journal::read(path) else {
        return;
    };
    let Ok(build_lock) = fs::OpenOptions::new().write(true).open(&first.lock) else {
        return;
    };
    if build_lock.lock().is_err() {
        return;
    }
    if let Ok(Some(journal)) = Journal::read(path).map(|j| j.filter(|j| j.lock == first.lock)) {
        journal.recover(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustc_is_run_without_the_log_and_job_slots_of_the_build() {
        let unit = WarmUnit {
            program: "rustc".to_owned(),
            args: vec!["--crate-name".to_owned(), "demo".to_owned()],
            env: vec![("OUT_DIR".to_owned(), Some("out".to_owned()))],
            cwd: None,
            outputs: Vec::new(),
            lock: String::new(),
        };
        let rustc = command(&unit);
        let env: Vec<_> = rustc
            .get_envs()
            .map(|(k, v)| (k.to_str().unwrap(), v.and_then(|v| v.to_str())))
            .collect();
        // 预热继承的是起它的那次构建的环境：日志和任务槽都不带给 rustc
        for name in ["RUSTC_LOG", "CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"] {
            assert!(env.contains(&(name, None)), "{env:?}");
        }
        assert!(env.contains(&("OUT_DIR", Some("out"))), "{env:?}");
    }

    #[cfg(unix)]
    #[test]
    fn objects_the_same_in_another_cache_become_its_clones() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let (ours, theirs) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(&ours).unwrap();
        fs::create_dir_all(&theirs).unwrap();
        for (name, a, b) in [
            ("same.o", "x", "x"),
            ("other.o", "x", "y"),
            ("dep-graph.bin", "x", "x"),
        ] {
            fs::write(ours.join(name), a).unwrap();
            fs::write(theirs.join(name), b).unwrap();
        }
        let ino = |p: &Path| fs::metadata(p).unwrap().ino();
        let before = [
            ino(&ours.join("same.o")),
            ino(&ours.join("other.o")),
            ino(&ours.join("dep-graph.bin")),
        ];
        clone_same_objects(&ours, &theirs);
        // 只换内容相同的 .o；换上来的是新文件，内容不变
        assert_ne!(ino(&ours.join("same.o")), before[0]);
        assert_eq!(fs::read_to_string(ours.join("same.o")).unwrap(), "x");
        assert_eq!(ino(&ours.join("other.o")), before[1]);
        assert_eq!(ino(&ours.join("dep-graph.bin")), before[2]);
        assert!(!ours.join("same.o.crateshare-tmp").exists());
        assert_eq!(
            incremental_dir(&["-C".into(), "incremental=/b/inc".into()]),
            Some(PathBuf::from("/b/inc"))
        );
        assert_eq!(
            incremental_dir(&["-Cincremental=/b/inc".into()]),
            Some(PathBuf::from("/b/inc"))
        );
    }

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
        crate::common::touch(&file).unwrap();
        assert!(stop.asked());
    }
}
