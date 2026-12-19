//! rustc's incremental caches, as `crateshare.share-incremental` starts
//! those of a build directory from other checkouts', and `cargo crateshare gc`
//! keeps one of each crate in the store when it removes those idle.
//!
//! A crate's incremental directory (`<crate name>-<hash>`) holds sessions:
//! `s-<time>-<random>-<hash>` directories, each finished one with its lock
//! file `s-<time>-<random>.lock`; rustc removes the others.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// Lists, in a build directory, the units compiled incrementally with
/// `share-incremental` on: `<crate>\t<-C metadata>\t<1 or 0>` lines, the
/// crate as [`started_line`] gives it, 1 when the unit's cache last started
/// from other checkouts' (its command line being the same in all of them).
/// The units of a crate share its incremental directory, telling theirs
/// apart by a hash crateshare does not compute.
const STARTED: &str = "crateshare/started-incremental";

/// The crates of `build` all of whose units' caches start from other
/// checkouts', see [`STARTED`]: only their caches are removed soon by
/// `cargo crateshare gc`, being quick to start again.
pub fn started(build: &Path) -> BTreeSet<String> {
    let units = started_units(build);
    // 两周内有说不清是哪个 crate 的单元：哪个都不早收。两周后它留下的缓存也照常过期了；
    // 多给一天，盖住构建结束后后台预热还在写的时候
    let kept_for = UNKNOWN_KEPT_FOR + UNKNOWN_MARGIN;
    if unknown_since(&units).is_some_and(|t| now().saturating_sub(t) <= kept_for) {
        return BTreeSet::new();
    }
    let mut crates: BTreeMap<String, bool> = BTreeMap::new();
    for (unit, yes) in units.into_iter().filter(|(u, _)| !u.starts_with(UNKNOWN)) {
        let krate = unit.split('\t').next().unwrap_or_default().to_owned();
        *crates.entry(krate).or_insert(true) &= yes;
    }
    crates
        .into_iter()
        .filter(|(_, yes)| *yes)
        .map(|(c, _)| c)
        .collect()
}

/// Whether `build` recorded an unidentifiable incremental build (e.g. through
/// a wrapper) within the two-week grace window before `now`.
pub fn has_recent_unknown(build: &Path, now: u64) -> bool {
    let units = started_units(build);
    let kept_for = UNKNOWN_KEPT_FOR + UNKNOWN_MARGIN;
    unknown_since(&units).is_some_and(|t| now.saturating_sub(t) <= kept_for)
}

/// The crate of a unit of [`STARTED`] that cannot be told, through a wrapper
/// or with arguments crateshare cannot read as rustc does: `*\t<seconds since
/// the Unix epoch>\t0`, when the last such build ended. For
/// [`UNKNOWN_KEPT_FOR`] and [`UNKNOWN_MARGIN`] after it, no crate's caches go
/// soon.
pub const UNKNOWN: &str = "*";

/// How long after a build with a unit [`UNKNOWN`] no crate's caches go soon:
/// as long as an incremental cache is kept when not started elsewhere.
pub const UNKNOWN_KEPT_FOR: u64 = 14 * 24 * 60 * 60;

/// What [`UNKNOWN_KEPT_FOR`] is given on top: the caches of a build may be
/// written after it ended, warming them in the background.
pub const UNKNOWN_MARGIN: u64 = 24 * 60 * 60;

/// The [`UNKNOWN`] line for a build at `at` (seconds since the Unix epoch).
pub fn unknown_unit(at: u64) -> String {
    format!("{UNKNOWN}\t{at}")
}

/// When the last build with a unit [`UNKNOWN`] was.
fn unknown_since(units: &BTreeMap<String, bool>) -> Option<u64> {
    units
        .keys()
        .filter_map(|u| u.strip_prefix(UNKNOWN)?.strip_prefix('\t')?.parse().ok())
        .max()
}

/// Moves the [`UNKNOWN`] line of `build`, if it has one, to `at`, when the
/// caches of its units were written later than the build that wrote it
/// ended (warming them, resumed by a later build): units it cannot tell
/// apart included, they are kept as long after. Callers hold a lock of the
/// build directory.
pub fn refresh_unknown(build: &Path, at: u64) -> io::Result<()> {
    if unknown_since(&started_units(build)).is_none_or(|t| t >= at) {
        return Ok(());
    }
    // 不建目录：构建目录刚被清掉就不管了
    write_started(build, &[(unknown_unit(at), false)].into(), false)
}

/// Seconds since the Unix epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The lines of [`STARTED`], by `<crate>\t<-C metadata>`.
fn started_units(build: &Path) -> BTreeMap<String, bool> {
    let text = fs::read_to_string(build.join(STARTED)).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let (unit, yes) = l.rsplit_once('\t')?;
            unit.contains('\t').then(|| (unit.to_owned(), yes == "1"))
        })
        .collect()
}

/// Records in [`STARTED`] whether the caches of `units` (by `<crate>\t<-C
/// metadata>`) started from other checkouts' in this build; callers hold a
/// lock of the build directory.
pub fn update_started(build: &Path, units: &BTreeMap<String, bool>) -> io::Result<()> {
    write_started(build, units, true)
}

/// [`update_started`], making the directory of [`STARTED`] when `make`.
fn write_started(build: &Path, units: &BTreeMap<String, bool>, make: bool) -> io::Result<()> {
    let old = started_units(build);
    let mut all = old.clone();
    all.extend(units.iter().map(|(u, y)| (u.clone(), *y)));
    // 说不清的单元只留最后一次
    let last = unknown_since(&all);
    all.retain(|u, _| !u.starts_with(UNKNOWN) || Some(u) == last.map(unknown_unit).as_ref());
    if all == old {
        return Ok(());
    }
    let path = build.join(STARTED);
    if let Some(dir) = path.parent().filter(|_| make) {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}", std::process::id()));
    let mut text = String::new();
    for (unit, yes) in &all {
        text.push_str(&format!("{unit}\t{}\n", if *yes { 1 } else { 0 }));
    }
    fs::write(&tmp, text)?;
    fs::rename(&tmp, &path)
}

/// The line of [`started`] for the crate directory `rel` (relative to the
/// build directory, `<incremental directory>/<crate name>-<hash>`).
pub fn started_line(rel: &Path) -> Option<String> {
    let dir = rel.parent()?;
    let (name, _) = rel.file_name()?.to_str()?.rsplit_once('-')?;
    let dir = dir.to_str()?.replace('\\', "/");
    Some(format!("{dir}/{name}"))
}

/// The directory of the store keeping, for the build directories that start
/// their incremental caches from other checkouts', one cache of each crate,
/// by rustc: `<STARTS>/<rustc key>/`, in [`start_dir`]s.
pub const STARTS: &str = "incremental-starts";

/// The directory of the store holding incremental caches shared directly across
/// checkouts when `crateshare.share-incremental = true`:
/// `<SHARED>/<rustc key>/<encoded rel>/<crate>-<hash>/`.
pub const SHARED: &str = "shared-incremental";

/// Lock file in the store's parent directory (`<store>/shared-incremental.lock`,
/// outside `v<FORMAT>/` so `cargo crateshare clear` never moves it away), coordinating
/// `clear`, bucket creation, `rustc`/`warm` shared leases, and `gc`.
pub const SHARED_ROOT_LOCK: &str = "shared-incremental.lock";

/// Lock files coordinating readers (`rustc`, `warm`), self-heal retries, and
/// `gc` per bucket inside `v<FORMAT>/`. Kept outside [`SHARED`] so cleaning or
/// removing a bucket directory never unlinks its lock file.
pub const SHARED_LOCKS: &str = "shared-incremental-locks";

/// Where earlier versions kept them, laid out as build directories are;
/// `cargo crateshare gc` removes it.
pub const OLD_STARTS: &str = "incremental";

/// The directory of the store keeping the starts of `rustc_key`, see
/// [`STARTS`].
pub fn starts_dir(store_root: &Path, rustc_key: &str) -> PathBuf {
    store_root.join(STARTS).join(rustc_key)
}

/// Whether `name` is a single normal path component that cannot escape a parent
/// directory or collide with hidden lock/tombstone names.
fn is_safe_component(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// The directory of the store shared directly as `-C incremental=<dir>` for
/// `rustc_key` and profile-relative incremental path `rel` (e.g.
/// `debug/incremental`). Rejects any non-normal path components.
pub fn shared_dir(store_root: &Path, rustc_key: &str, rel: &Path) -> Option<PathBuf> {
    if !is_safe_component(rustc_key) {
        return None;
    }
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => {
                let s = s.to_str()?;
                if s.is_empty() || s.contains('\0') {
                    return None;
                }
                parts.push(s);
            }
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let rel_str = parts.join("/");
    let encoded = rel_str
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('/', SLASH);
    let name = if encoded.len() <= LONGEST && is_safe_component(&encoded) {
        encoded
    } else {
        let hash = crate::hash::hash_bytes(rel_str.as_bytes()).to_hex();
        format!("#{}", &hash[..32])
    };
    Some(store_root.join(SHARED).join(rustc_key).join(name))
}

/// Whether `path` exists as a real directory and not a symbolic link.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Creates `path` if missing and verifies it is a real directory (not a symlink).
fn ensure_real_dir(path: &Path) -> bool {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return false,
    }
    is_real_dir(path)
}

/// Opens the store-level root lock `<store>/shared-incremental.lock` (outside
/// `v<FORMAT>/`, so `cargo crateshare clear` never moves its inode).
fn open_root_lock_in(store_dir: &Path, create: bool) -> io::Result<fs::File> {
    if !is_real_dir(store_dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "store directory is not a real directory",
        ));
    }
    let lock_path = store_dir.join(SHARED_ROOT_LOCK);
    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared incremental root lock path is not a regular file",
            ));
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    if create {
        opts.create(true).truncate(false).write(true);
    }
    opts.open(lock_path)
}

fn root_lock_dir(store_root: &Path) -> io::Result<&Path> {
    store_root.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "store root has no parent directory for root lock",
        )
    })
}

/// Ensures the shared incremental directory for `(rustc_key, rel)` exists
/// inside `store_root` with every level verified to be a real directory (no
/// symlinks) whose canonical path stays within `store_root`. Coordinates with
/// `cargo crateshare clear` through `<store>/shared-incremental.lock`.
#[allow(
    clippy::disallowed_methods,
    reason = "crateshare-store does not depend on cargo::util::flock"
)]
pub fn ensure_shared_dir(store_root: &Path, rustc_key: &str, rel: &Path) -> Option<PathBuf> {
    let dir = shared_dir(store_root, rustc_key, rel)?;
    let store_dir = root_lock_dir(store_root).ok()?;
    let root_lock = open_root_lock_in(store_dir, true).ok()?;
    root_lock.lock_shared().ok()?;
    if !is_real_dir(store_root) {
        return None;
    }
    let shared_root = store_root.join(SHARED);
    let rustc_dir = shared_root.join(rustc_key);
    for level in [&shared_root, &rustc_dir, &dir] {
        if !ensure_real_dir(level) {
            return None;
        }
    }
    verify_shared_bucket(store_root, &dir)?;
    Some(dir)
}

/// Derives the `store_root` (`<store>/v<FORMAT>`) that owns `shared_bucket`
/// directly from its path `<store_root>/shared-incremental/<rustc>/<bucket>`,
/// verifying that every level is a real directory inside `store_root`.
pub fn shared_store_root_of(shared_bucket: &Path) -> Option<PathBuf> {
    let rustc_dir = shared_bucket.parent()?;
    let shared_root = rustc_dir.parent()?;
    if shared_root.file_name()? != std::ffi::OsStr::new(SHARED) {
        return None;
    }
    let store_root = shared_root.parent()?;
    verify_shared_bucket(store_root, shared_bucket)?;
    Some(store_root.to_path_buf())
}

/// Verifies `shared_bucket` is a genuine `<store_root>/shared-incremental/<rustc>/<bucket>`
/// directory with no symlinks at any level and canonical containment inside
/// `store_root`, returning `(rustc_key, bucket_name)`.
pub fn verify_shared_bucket(store_root: &Path, shared_bucket: &Path) -> Option<(String, String)> {
    let shared_root = store_root.join(SHARED);
    let rel = shared_bucket.strip_prefix(&shared_root).ok()?;
    let mut comps = rel.components();
    let rustc_key = match comps.next() {
        Some(Component::Normal(s)) => s.to_str()?.to_owned(),
        _ => return None,
    };
    let bucket = match comps.next() {
        Some(Component::Normal(s)) => s.to_str()?.to_owned(),
        _ => return None,
    };
    if comps.next().is_some() || !is_safe_component(&rustc_key) || !is_safe_component(&bucket) {
        return None;
    }
    let rustc_dir = shared_root.join(&rustc_key);
    for level in [store_root, &shared_root, &rustc_dir, shared_bucket] {
        if !is_real_dir(level) {
            return None;
        }
    }
    let canon_root = fs::canonicalize(store_root).ok()?;
    let canon_bucket = fs::canonicalize(shared_bucket).ok()?;
    if !canon_bucket.starts_with(&canon_root) {
        return None;
    }
    Some((rustc_key, bucket))
}

fn open_bucket_lock_file(store_root: &Path, file_name: &str, create: bool) -> io::Result<fs::File> {
    if !is_real_dir(store_root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "store root is not a real directory",
        ));
    }
    let locks_dir = store_root.join(SHARED_LOCKS);
    if create {
        if !ensure_real_dir(&locks_dir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared incremental lock directory is not a real directory",
            ));
        }
    } else if !is_real_dir(&locks_dir) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "shared incremental lock directory does not exist",
        ));
    }
    let lock_path = locks_dir.join(file_name);
    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared incremental lock path is not a regular file",
            ));
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    if create {
        opts.create(true).truncate(false).write(true);
    }
    opts.open(lock_path)
}

fn bucket_lock_name(rustc_key: &str, bucket: &str) -> String {
    let raw = format!("{rustc_key}--{bucket}.lock");
    if raw.len() <= 120 && is_safe_component(&raw) {
        raw
    } else {
        let hash = crate::hash::hash_bytes(format!("{rustc_key}\0{bucket}").as_bytes()).to_hex();
        format!("b-{}.lock", &hash[..32])
    }
}

/// Shared lease held across the lifetime of a `rustc` or `warm` process using a
/// shared incremental bucket. Multiple builds can hold shared leases on the
/// same bucket concurrently, while GC, self-heal deletion, and `cargo crateshare clear`
/// take an exclusive lock before removing anything.
pub struct SharedIncLease {
    #[cfg_attr(
        not(unix),
        allow(
            dead_code,
            reason = "kept alive for the OS file lock; fd cloning is Unix-only"
        )
    )]
    root: fs::File,
    #[cfg_attr(
        not(unix),
        allow(
            dead_code,
            reason = "kept alive for the OS file lock; fd cloning is Unix-only"
        )
    )]
    bucket: fs::File,
}

impl SharedIncLease {
    /// Clones the underlying lock descriptors as `OwnedFd` so a spawned child
    /// process on Unix can clear `FD_CLOEXEC` in `pre_exec` and keep the lease
    /// alive even if the parent process is killed.
    #[cfg(unix)]
    pub fn try_clone_fds(&self) -> io::Result<Vec<std::sync::Arc<std::os::fd::OwnedFd>>> {
        let root_fd: std::os::fd::OwnedFd = self.root.try_clone()?.into();
        let bucket_fd: std::os::fd::OwnedFd = self.bucket.try_clone()?.into();
        Ok(vec![
            std::sync::Arc::new(root_fd),
            std::sync::Arc::new(bucket_fd),
        ])
    }
}

/// Exclusive lock on a single shared incremental bucket, held while cleaning or
/// removing directories inside that bucket.
pub struct SharedBucketLock {
    root: fs::File,
    bucket: fs::File,
}

impl Drop for SharedBucketLock {
    #[allow(
        clippy::disallowed_methods,
        reason = "crateshare-store does not depend on cargo::util::flock"
    )]
    fn drop(&mut self) {
        // 只关文件不够：别的线程正在起的子进程在运行程序之前持有所有打开文件的副本，锁也跟着留下
        let _ = self.bucket.unlock();
        let _ = self.root.unlock();
    }
}

/// Acquires a shared lease on `shared_bucket`: locks the stable store-level
/// `shared-incremental.lock` first, re-verifies `shared_bucket` inside
/// `store_root`, then locks the per-bucket lock file.
#[allow(
    clippy::disallowed_methods,
    reason = "crateshare-store does not depend on cargo::util::flock"
)]
pub fn lock_shared_bucket_shared(
    store_root: &Path,
    shared_bucket: &Path,
) -> io::Result<SharedIncLease> {
    let store_dir = root_lock_dir(store_root)?;
    let root_lock = open_root_lock_in(store_dir, true)?;
    root_lock.lock_shared()?;
    // 拿到稳定根锁后再校验桶仍在有效 store_root 内，防止等锁期间 clear 移走 v<FORMAT>
    let Some((rustc_key, bucket)) = verify_shared_bucket(store_root, shared_bucket) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid shared incremental bucket",
        ));
    };
    let bucket_lock =
        open_bucket_lock_file(store_root, &bucket_lock_name(&rustc_key, &bucket), true)?;
    bucket_lock.lock_shared()?;
    if verify_shared_bucket(store_root, shared_bucket).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shared incremental bucket changed while acquiring lock",
        ));
    }
    Ok(SharedIncLease {
        root: root_lock,
        bucket: bucket_lock,
    })
}

/// Tries to acquire an exclusive lock on `shared_bucket` without blocking.
/// Returns `Ok(None)` if any `rustc`, `warm`, `gc`, or `clear` holds a
/// conflicting lock.
#[allow(
    clippy::disallowed_methods,
    reason = "crateshare-store does not depend on cargo::util::flock"
)]
pub fn try_lock_shared_bucket_exclusive(
    store_root: &Path,
    shared_bucket: &Path,
) -> io::Result<Option<SharedBucketLock>> {
    let store_dir = root_lock_dir(store_root)?;
    let root_lock = open_root_lock_in(store_dir, true)?;
    if root_lock.try_lock_shared().is_err() {
        return Ok(None);
    }
    // 拿不到桶锁时已拿到的根锁也显式放开
    let release = |e| {
        let _ = root_lock.unlock();
        e
    };
    let Some((rustc_key, bucket)) = verify_shared_bucket(store_root, shared_bucket) else {
        return Err(release(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid shared incremental bucket",
        )));
    };
    let bucket_lock =
        open_bucket_lock_file(store_root, &bucket_lock_name(&rustc_key, &bucket), true)
            .map_err(release)?;
    if bucket_lock.try_lock().is_err() {
        let _ = root_lock.unlock();
        return Ok(None);
    }
    Ok(Some(SharedBucketLock {
        root: root_lock,
        bucket: bucket_lock,
    }))
}

/// Read-only check used by `gc -n` dry runs: tests whether `shared_bucket` is
/// currently locked without ever creating lock directories or lock files.
#[allow(
    clippy::disallowed_methods,
    reason = "crateshare-store does not depend on cargo::util::flock"
)]
pub fn is_shared_bucket_locked_readonly(store_root: &Path, shared_bucket: &Path) -> bool {
    let Some((rustc_key, bucket)) = verify_shared_bucket(store_root, shared_bucket) else {
        return true;
    };
    if let Ok(store_dir) = root_lock_dir(store_root) {
        match open_root_lock_in(store_dir, false) {
            // 只是看看有没有人占着：拿到了就显式放开，免得别的线程正在起的子进程带着它
            Ok(root_lock) => match root_lock.try_lock_shared() {
                Ok(()) => {
                    let _ = root_lock.unlock();
                }
                Err(fs::TryLockError::WouldBlock) => return true,
                Err(fs::TryLockError::Error(_)) => {}
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return true,
        }
    }
    match open_bucket_lock_file(store_root, &bucket_lock_name(&rustc_key, &bucket), false) {
        Ok(bucket_lock) => match bucket_lock.try_lock() {
            Ok(()) => {
                let _ = bucket_lock.unlock();
                false
            }
            Err(fs::TryLockError::WouldBlock) => true,
            Err(fs::TryLockError::Error(_)) => false,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Unconditionally tries to acquire an exclusive lock on the store-level
/// `<store_dir>/shared-incremental.lock` without blocking. Called by
/// `cargo crateshare clear` before moving `v<FORMAT>` away, even when
/// `shared-incremental/` has not been created yet. Returns `Ok(None)` if any
/// build, bucket creation, or `warm` process holds a shared lease.
#[allow(
    clippy::disallowed_methods,
    reason = "crateshare-store does not depend on cargo::util::flock"
)]
pub fn try_lock_shared_root_exclusive(store_dir: &Path) -> io::Result<Option<fs::File>> {
    let root_lock = open_root_lock_in(store_dir, true)?;
    match root_lock.try_lock() {
        Ok(()) => Ok(Some(root_lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Removes a file, symlink, or directory tree (handling read-only entries)
/// using stdlib's TOCTOU-resistant `remove_dir_all` first, and falling back to
/// descriptor-anchored permission updates that never traverse concurrent
/// symlinks.
pub fn safe_remove_tree(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return fs::remove_file(path);
    }
    if !meta.is_dir() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            #[cfg(unix)]
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                make_file_writable_nofollow(path)?;
                fs::remove_file(path)
            }
            Err(e) => Err(e),
        };
    }
    // 优先走标准库抗竞态的 remove_dir_all（Unix openat(O_NOFOLLOW)/unlinkat，
    // Windows NtCreateFile + FILE_OPEN_REPARSE_POINT），绝不跨越并发换入的软链；
    // 仅在 Unix 上用纯 fd 锚定的 openat(O_NOFOLLOW)/fchmod 做权限回退，非 Unix 失败直接返回
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        #[cfg(unix)]
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            make_tree_writable_nofollow(path)?;
            match fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn make_file_writable_nofollow(path: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: O_NOFOLLOW ensures a symlink is rejected (ELOOP) instead of followed.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(err)
        };
    }
    let res = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFREG {
            let mode = (st.st_mode & 0o7777) | 0o200;
            if libc::fchmod(fd, mode) != 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        } else {
            Ok(())
        }
    };
    unsafe {
        libc::close(fd);
    }
    res
}

#[cfg(unix)]
fn make_tree_writable_nofollow(root: &Path) -> io::Result<()> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt as _;

    fn walk_dir_fd(dirfd: libc::c_int) -> io::Result<()> {
        // SAFETY: `dirfd` was opened with O_DIRECTORY | O_NOFOLLOW; fstat/fchmod operate
        // strictly on that validated descriptor, never by path name.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(dirfd, &mut st) != 0 {
                let err = io::Error::last_os_error();
                libc::close(dirfd);
                return Err(err);
            }
            if (st.st_mode & 0o700) != 0o700 {
                let _ = libc::fchmod(dirfd, (st.st_mode & 0o7777) | 0o700);
            }
            let dir = libc::fdopendir(dirfd);
            if dir.is_null() {
                let err = io::Error::last_os_error();
                libc::close(dirfd);
                return Err(err);
            }
            let mut sub_fds = Vec::new();
            loop {
                let ent = libc::readdir(dir);
                if ent.is_null() {
                    break;
                }
                let name = CStr::from_ptr((*ent).d_name.as_ptr());
                let bytes = name.to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                // 仅按 dirfd 相对打开真实子目录（O_NOFOLLOW | O_DIRECTORY），软链与普通文件均返回错误跳过
                let child = libc::openat(
                    dirfd,
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                );
                if child >= 0 {
                    sub_fds.push(child);
                }
            }
            libc::closedir(dir);
            for child in sub_fds {
                let _ = walk_dir_fd(child);
            }
        }
        Ok(())
    }

    let cpath = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(err)
        };
    }
    walk_dir_fd(fd)
}

/// What [`start_dir`] writes for `/`.
const SLASH: &str = "%2F";

/// The longest incremental directory [`start_dir`] writes as it is.
const LONGEST: usize = 96;

/// The directory of `starts` ([`starts_dir`]) keeping the start of a build
/// directory's crate directory `rel` (relative to the build directory,
/// `<incremental directory>/<crate name>-<hash>`): a single level, so that
/// where a crate directory is never depends on how directories are laid
/// out, `<incremental directory>%2F<crate name>-<hash>`, the incremental
/// directory with `%`, `#` and `/` written `%25`, `%23` and `%2F`. When the
/// incremental directory is longer than [`LONGEST`] that way, or the name
/// longer than a file name can be, `#<hash of both>%2F<hash>`.
pub fn start_dir(starts: &Path, rel: &Path) -> Option<PathBuf> {
    let crate_dir = rel.file_name()?.to_str()?;
    let (crate_name, hash) = crate_dir.rsplit_once('-')?;
    let (plain, hashed) = names(rel.parent()?, crate_name)?;
    let name = match plain {
        Some(dir) if dir.len() + SLASH.len() + crate_dir.len() <= 255 => {
            format!("{dir}{SLASH}{crate_dir}")
        }
        _ => format!("{hashed}{hash}"),
    };
    Some(starts.join(name))
}

/// What the names of the [`start_dir`]s of `crate_name` compiled with the
/// incremental directory `rel` start with: written as it is (when not too
/// long), up to the crate directory; hashed, up to the crate directory's
/// hash.
fn names(rel: &Path, crate_name: &str) -> Option<(Option<String>, String)> {
    let rel = rel.to_str()?.replace('\\', "/");
    let encoded = rel
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('/', SLASH);
    let hash = crate::hash::hash_bytes(format!("{rel}\0{crate_name}").as_bytes()).to_hex();
    Some((
        (encoded.len() <= LONGEST).then_some(encoded),
        format!("#{}{SLASH}", &hash[..32]),
    ))
}

/// Whether `name` is that of a [`start_dir`]: crate directories being in
/// incremental directories, it has a `/`.
pub fn is_start_dir(name: &str) -> bool {
    name.contains(SLASH)
}

/// The [`start_dir`]s in `starts` of the crate `crate_name` compiled with the
/// incremental directory `rel` (relative to its build directory), with the
/// name of the crate directory each is the start of.
pub fn start_dirs(starts: &Path, rel: &Path, crate_name: &str) -> Vec<(PathBuf, String)> {
    let Some((plain, hashed)) = names(rel, crate_name) else {
        return Vec::new();
    };
    let plain = plain.map(|dir| format!("{dir}{SLASH}{crate_name}-"));
    fs::read_dir(starts)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            // 剩下的是 crate 目录名里的哈希：没有 % 和 -
            let hash = plain
                .as_deref()
                .and_then(|p| name.strip_prefix(p))
                .or_else(|| name.strip_prefix(&hashed))?;
            (!hash.is_empty() && !hash.contains(['%', '-']))
                .then(|| (e.path(), format!("{crate_name}-{hash}")))
        })
        .collect()
}

/// The lock file of session `s-<time>-<random>-<hash>`: `s-<time>-<random>.lock`.
pub fn lock_name(session: &str) -> Option<String> {
    let mut parts = session.splitn(4, '-');
    let (s, time, random, _) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (s == "s").then(|| format!("{s}-{time}-{random}.lock"))
}

/// The finished sessions in a crate's incremental directory, those with
/// their lock file, and when they were made.
pub fn finished_sessions(crate_dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(list) = fs::read_dir(crate_dir) else {
        return Vec::new();
    };
    list.flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.ends_with("-working") {
                return None;
            }
            let lock = crate_dir.join(lock_name(&name)?);
            let meta = e.metadata().ok()?;
            if !meta.is_dir() || !lock.is_file() {
                return None;
            }
            Some((e.path(), meta.modified().ok()?))
        })
        .collect()
}

/// The newest of [`finished_sessions`].
pub fn newest_session(crate_dir: &Path) -> Option<(PathBuf, SystemTime)> {
    finished_sessions(crate_dir)
        .into_iter()
        .max_by_key(|(_, at)| *at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_names() {
        assert_eq!(
            lock_name("s-hovc74uq4h-0tn9nzv-apwvxufbmsjaqydinhzl7irdz").as_deref(),
            Some("s-hovc74uq4h-0tn9nzv.lock")
        );
        assert_eq!(lock_name("s-hovc74uq4h"), None);
        assert_eq!(lock_name("x-a-b-c"), None);
    }

    #[test]
    fn started_crates() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path();
        fs::create_dir_all(build.join("crateshare")).unwrap();
        assert!(started(build).is_empty());
        let line = started_line(Path::new("debug/incremental/nsh_core-2vn3ed884msxu")).unwrap();
        assert_eq!(line, "debug/incremental/nsh_core");
        let unit = |c: &str, m: &str, yes| (format!("{c}\t{m}"), yes);
        update_started(build, &[unit(&line, "lib", true)].into()).unwrap();
        update_started(build, &[unit("debug/incremental/bar", "lib", true)].into()).unwrap();
        assert_eq!(
            started(build),
            ["debug/incremental/bar".to_owned(), line.clone()].into()
        );
        // 同名的另一个单元（如测试）不是从别处起步的：整个 crate 都不算
        update_started(build, &[unit(&line, "test", false)].into()).unwrap();
        assert_eq!(started(build), ["debug/incremental/bar".to_owned()].into());
        // 说不清是哪个 crate 的单元没从别处起步：哪个都不算
        let long_ago = now() - UNKNOWN_KEPT_FOR - UNKNOWN_MARGIN - 60;
        update_started(build, &[(unknown_unit(long_ago), false)].into()).unwrap();
        assert_eq!(started(build), ["debug/incremental/bar".to_owned()].into());
        update_started(build, &[(unknown_unit(now()), false)].into()).unwrap();
        assert!(started(build).is_empty());
        // 只留最后一次；它过了两周就不再作数
        assert_eq!(
            started_units(build)
                .keys()
                .filter(|u| u.starts_with(UNKNOWN))
                .count(),
            1
        );
        let units = started_units(build);
        let mut text = String::new();
        for (u, yes) in &units {
            let u = if u.starts_with(UNKNOWN) {
                unknown_unit(long_ago)
            } else {
                u.clone()
            };
            text.push_str(&format!("{u}\t{}\n", if *yes { 1 } else { 0 }));
        }
        fs::write(build.join(STARTED), text).unwrap();
        assert_eq!(started(build), ["debug/incremental/bar".to_owned()].into());
        // 预热晚写的：标记挪到那时；没有标记的不加
        refresh_unknown(build, long_ago + 30).unwrap();
        assert_eq!(unknown_since(&started_units(build)), Some(long_ago + 30));
        refresh_unknown(build, long_ago).unwrap();
        assert_eq!(unknown_since(&started_units(build)), Some(long_ago + 30));
        let other = tempfile::tempdir().unwrap();
        refresh_unknown(other.path(), now()).unwrap();
        assert!(started_units(other.path()).is_empty());
        assert!(!other.path().join("crateshare").exists());
        // 库再次起步也不改变：测试那份的状态还在
        update_started(build, &[unit(&line, "lib", true)].into()).unwrap();
        assert_eq!(started(build), ["debug/incremental/bar".to_owned()].into());
        update_started(build, &[unit(&line, "test", true)].into()).unwrap();
        assert_eq!(
            started(build),
            ["debug/incremental/bar".to_owned(), line].into()
        );
    }

    #[test]
    fn start_dirs_are_one_level() {
        let dir = tempfile::tempdir().unwrap();
        let starts = dir.path();
        let rel = Path::new("aarch64-apple-darwin/incremental/incremental/foo-1");
        let d = start_dir(starts, rel).unwrap();
        assert_eq!(
            d,
            starts.join("aarch64-apple-darwin%2Fincremental%2Fincremental%2Ffoo-1")
        );
        assert!(is_start_dir(d.file_name().unwrap().to_str().unwrap()));
        // % 也编码：不同的路径不会撞名
        assert_ne!(
            start_dir(starts, Path::new("a%2Fb/incremental/foo-1")),
            start_dir(starts, Path::new("a/b/incremental/foo-1"))
        );
        fs::create_dir_all(&d).unwrap();
        fs::create_dir_all(start_dir(starts, Path::new("debug/incremental/foo-2")).unwrap())
            .unwrap();
        fs::create_dir_all(
            start_dir(
                starts,
                Path::new("aarch64-apple-darwin/incremental/incremental/foo_bar-3"),
            )
            .unwrap(),
        )
        .unwrap();
        let found = start_dirs(
            starts,
            Path::new("aarch64-apple-darwin/incremental/incremental"),
            "foo",
        );
        assert_eq!(found, [(d, "foo-1".to_owned())]);
        // 很长的增量目录、很长的 crate 名：按哈希命名，仍是一层、放得下，也找得回来
        let long = format!("{}/debug/incremental", "t".repeat(200));
        let d = start_dir(starts, &Path::new(&long).join("foo-4")).unwrap();
        let long_crate = "c".repeat(240);
        let e = start_dir(
            starts,
            &Path::new("debug/incremental").join(format!("{long_crate}-5")),
        )
        .unwrap();
        for d in [&d, &e] {
            let name = d.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with('#') && name.len() < 64 && is_start_dir(name));
            fs::create_dir_all(d).unwrap();
        }
        assert_eq!(
            start_dirs(starts, Path::new(&long), "foo"),
            [(d, "foo-4".to_owned())]
        );
        assert_eq!(
            start_dirs(starts, Path::new("debug/incremental"), &long_crate),
            [(e, format!("{long_crate}-5"))]
        );
        // 不同 crate 的哈希名不混
        assert!(start_dirs(starts, Path::new(&long), "bar").is_empty());
        // # 也编码：写出来的目录名不会和按哈希命名的撞
        assert!(
            start_dir(starts, Path::new("#x/incremental/foo-1"))
                .unwrap()
                .ends_with("%23x%2Fincremental%2Ffoo-1")
        );
    }

    #[test]
    fn sessions_need_their_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let c = dir.path();
        for s in ["s-a-1-x", "s-b-2-y", "s-c-3-working"] {
            fs::create_dir(c.join(s)).unwrap();
        }
        fs::write(c.join("s-a-1.lock"), b"").unwrap();
        fs::write(c.join("s-c-3.lock"), b"").unwrap();
        let found: Vec<_> = finished_sessions(c).into_iter().map(|(p, _)| p).collect();
        assert_eq!(found, [c.join("s-a-1-x")]);
        assert_eq!(newest_session(c).map(|(p, _)| p), Some(c.join("s-a-1-x")));
    }

    #[test]
    fn shared_dir_rejects_traversal_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let store = store_dir.join(format!("v{}", crate::FORMAT));
        fs::create_dir_all(&store).unwrap();
        assert!(shared_dir(&store, "../escape", Path::new("debug/incremental")).is_none());
        assert!(shared_dir(&store, ".hidden", Path::new("debug/incremental")).is_none());
        assert!(shared_dir(&store, "rustc1", Path::new("../debug")).is_none());
        assert!(shared_dir(&store, "rustc1", Path::new("/abs/path")).is_none());
        // 首次建桶之前根锁就与 clear 共享同一稳定文件 <store>/shared-incremental.lock
        let ok = ensure_shared_dir(&store, "rustc1", Path::new("debug/incremental")).unwrap();
        assert!(verify_shared_bucket(&store, &ok).is_some());
        assert_eq!(shared_store_root_of(&ok).as_deref(), Some(store.as_path()));
        // 尚未创建桶锁文件时，只读检查绝不创建任何文件且返回未锁
        assert!(!is_shared_bucket_locked_readonly(&store, &ok));
        assert!(!store.join(SHARED_LOCKS).exists());

        // 共享租约持有期间，独占桶锁、只读检查与独占根锁都必须识别为占用
        let lease = lock_shared_bucket_shared(&store, &ok).unwrap();
        assert!(is_shared_bucket_locked_readonly(&store, &ok));
        assert!(
            try_lock_shared_bucket_exclusive(&store, &ok)
                .unwrap()
                .is_none()
        );
        assert!(
            try_lock_shared_root_exclusive(&store_dir)
                .unwrap()
                .is_none()
        );
        drop(lease);
        assert!(!is_shared_bucket_locked_readonly(&store, &ok));
        assert!(
            try_lock_shared_bucket_exclusive(&store, &ok)
                .unwrap()
                .is_some()
        );
        assert!(
            try_lock_shared_root_exclusive(&store_dir)
                .unwrap()
                .is_some()
        );

        #[cfg(unix)]
        {
            let outside = dir.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            let victim = outside.join("victim.txt");
            fs::write(&victim, b"keep").unwrap();
            let mut perm = fs::metadata(&victim).unwrap().permissions();
            perm.set_readonly(true);
            fs::set_permissions(&victim, perm).unwrap();

            let link_bucket = store.join(SHARED).join("rustc2");
            fs::create_dir_all(&link_bucket).unwrap();
            let sym = link_bucket.join("debug%2Fincremental");
            std::os::unix::fs::symlink(&outside, &sym).unwrap();
            assert!(ensure_shared_dir(&store, "rustc2", Path::new("debug/incremental")).is_none());
            assert!(verify_shared_bucket(&store, &sym).is_none());

            // safe_remove_tree 删除含只读目录和指向外部只读文件软链的目录时，绝不改外部权限或删外部文件
            let tree = dir.path().join("tree");
            let ro_sub = tree.join("ro");
            fs::create_dir_all(&ro_sub).unwrap();
            fs::write(ro_sub.join("inner.txt"), b"x").unwrap();
            std::os::unix::fs::symlink(&outside, tree.join("link_dir")).unwrap();
            std::os::unix::fs::symlink(&victim, tree.join("link_file")).unwrap();
            let mut rperm = fs::metadata(&ro_sub).unwrap().permissions();
            rperm.set_readonly(true);
            fs::set_permissions(&ro_sub, rperm).unwrap();
            safe_remove_tree(&tree).unwrap();
            assert!(!tree.exists());
            assert!(victim.exists());
            assert!(fs::metadata(&victim).unwrap().permissions().readonly());

            let mut perm = fs::metadata(&victim).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false, reason = "test cleanup")]
            perm.set_readonly(false);
            fs::set_permissions(&victim, perm).unwrap();
        }
    }
}
