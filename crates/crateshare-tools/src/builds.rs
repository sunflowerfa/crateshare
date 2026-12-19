//! Cleaning the build directories registered in the store, the second half
//! of `cargo crateshare gc`.
//!
//! Each build marks the directory of every unit of its graph used, fresh or
//! not (the new layout gives each unit its own directory). In each profile
//! directory of a build directory still there, `gc` removes:
//!
//! - unit directories no build used for a week (a month in private
//!   profiles, which are never restored from the store);
//! - incremental caches rustc did not touch for two weeks, or for ten
//!   minutes in build directories that start theirs from other checkouts'
//!   (`share-incremental`): of those, the newest session goes into the
//!   store, when newer than the one kept there for the crate, so that a
//!   cache can still start from it (a rename: no space is taken);
//! - what the old layout of Cargo left (`deps`, `.fingerprint`, build
//!   script directories named `<package>-<hash>`), unused for a week;
//! - the object files rustc left beside a library in the units kept, which
//!   builds now remove when they compile it (programs read the copies inside
//!   the library).
//!
//! A build directory that has not built for longer than `crateshare.max-idle`
//! is cleared instead: in each of its profile directories, everything Cargo
//! built (the unit and incremental directories, what the old layout left, and
//! the programs and libraries it put at the top and in `examples/`, as their
//! dep-info files name them); what tests wrote there is left.
//!
//! A unit removed is restored from the store, or compiled, when a build
//! needs it again. A profile directory is skipped while any Cargo holds it:
//! `gc` takes both the lock Cargo takes now (`.cargo-build-lock`) and the one
//! older Cargo takes (`.cargo-lock`), without waiting.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crateshare_store::CheckoutUse;
use crateshare_store::incremental::{
    OLD_STARTS, SHARED, STARTS, finished_sessions, has_recent_unknown,
    is_shared_bucket_locked_readonly, is_start_dir, lock_name, newest_session, start_dir, started,
    started_line, try_lock_shared_bucket_exclusive, verify_shared_bucket,
};

use crate::gc::{DAY, modified, tree_bytes};
use crate::remove_tree;

const UNIT_KEPT_FOR: u64 = 7 * DAY;
const PRIVATE_UNIT_KEPT_FOR: u64 = 30 * DAY;
pub(crate) const INCREMENTAL_KEPT_FOR: u64 = 14 * DAY;
/// How long an incremental cache stays in a build directory that starts its
/// caches from other checkouts': a cache started again costs seconds.
const STARTED_INCREMENTAL_KEPT_FOR: u64 = 10 * 60;
const OLD_LAYOUT_KEPT_FOR: u64 = 7 * DAY;
/// Incremental cache directories kept per crate name in a profile or shared
/// incremental directory, most recently used first, whenever they were used.
const KEEP_INCREMENTAL: usize = 2;
/// Those used this recently are in rotation, and kept up to
/// [`KEEP_IN_ROTATION`]: the library, its unit tests, `cargo clippy` and each
/// selection of packages enabling other features have one each, and an edit
/// tested by several commands uses them in turn.
const IN_ROTATION_FOR: u64 = DAY;
const KEEP_IN_ROTATION: usize = 16;
/// Active `-working` sessions modified within this window are skipped while
/// cleaning shared incremental directories.
const WORKING_GRACE: u64 = 60 * 60;

/// What cleaning a build directory found or did.
#[derive(Debug, Default, PartialEq)]
pub struct Cleaned {
    pub units: usize,
    pub incremental: usize,
    pub old_layout: usize,
    /// Object files left beside libraries.
    pub objects: usize,
    pub bytes: u64,
    /// Profile directories skipped while a build held them.
    pub busy: usize,
}

/// Cleans the build directory `build` at `now`, or only counts what would
/// go when `dry_run`; `starts` is where the store keeps its incremental
/// caches, when it starts them from other checkouts'.
#[cfg(test)]
pub fn clean(
    build: &Path,
    private_profiles: &[String],
    now: u64,
    dry_run: bool,
    starts: Option<&Path>,
) -> Cleaned {
    clean_checkout(build, private_profiles, now, dry_run, starts, None, None)
}

/// Cleans the build directory `build` at `now`. When `idle_incremental_for` is
/// set (for checkouts idle for more than a day), private incremental caches
/// older than that window are reclaimed while compiled unit artifacts stay
/// intact, re-verifying both the checkout registration and wrapper grace
/// period while holding the profile lock.
pub fn clean_checkout(
    build: &Path,
    private_profiles: &[String],
    now: u64,
    dry_run: bool,
    starts: Option<&Path>,
    idle_incremental_for: Option<u64>,
    checkout_file: Option<&Path>,
) -> Cleaned {
    let mut out = Cleaned::default();
    for profile in profile_dirs(build) {
        let _locks = if dry_run {
            ProfileLocks(Vec::new())
        } else {
            match lock_profile(&profile) {
                Some(locks) => locks,
                None => {
                    out.busy += 1;
                    continue;
                }
            }
        };
        // 拿到 profile 锁后再复核登记的 last_build 与 wrapper 保护标记，消除 TOCTOU 竞态
        let idle_inc_limit = idle_incremental_for.filter(|&limit| {
            if has_recent_unknown(build, now) {
                return false;
            }
            match checkout_file {
                Some(file) => CheckoutUse::read_with_mtime(file)
                    .is_some_and(|used| now.saturating_sub(used.last_build) > limit),
                None => true,
            }
        });
        let private = profile
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| private_profiles.iter().any(|p| p == n));
        let unit_age = if private {
            PRIVATE_UNIT_KEPT_FOR
        } else {
            UNIT_KEPT_FOR
        };
        // 只有从别处起步的 crate 丢了缓存才便宜；其余照旧两周
        let started = if starts.is_some() {
            started(build)
        } else {
            Default::default()
        };
        let quick = |path: &Path| {
            path.strip_prefix(build)
                .ok()
                .and_then(started_line)
                .is_some_and(|l| started.contains(&l))
        };
        // 增量缓存按 crate 名分组排序，每个 crate 保留几份见 over_count，
        // 避免特性/元数据变化反复新建目录把 target/incremental 撑到数十 GB
        let mut inc_dirs: Vec<(PathBuf, u64)> = Vec::new();
        for (path, kind) in candidates(&profile) {
            if kind == Kind::Incremental {
                if let Some(at) = newest_inc_modified(&path) {
                    inc_dirs.push((path, at));
                }
                continue;
            }
            let kept_for = match kind {
                Kind::Unit => unit_age,
                Kind::OldLayout => OLD_LAYOUT_KEPT_FOR,
                Kind::Incremental => unreachable!(),
            };
            let Some(at) = modified(&path) else {
                continue;
            };
            if now.saturating_sub(at) <= kept_for {
                if kind == Kind::Unit {
                    let (n, bytes) = loose_objects(&path.join("out"), dry_run);
                    out.objects += n;
                    out.bytes += bytes;
                }
                continue;
            }
            let bytes = tree_bytes(&path);
            if !dry_run && remove_out_of_sight(&path).is_err() {
                continue;
            }
            out.bytes += bytes;
            match kind {
                Kind::Unit => out.units += 1,
                Kind::OldLayout => out.old_layout += 1,
                Kind::Incremental => unreachable!(),
            }
        }
        inc_dirs.sort_by(|(pa, ta), (pb, tb)| tb.cmp(ta).then_with(|| pa.cmp(pb)));
        let mut seen_per_crate: BTreeMap<String, usize> = BTreeMap::new();
        for (path, at) in inc_dirs {
            let rank = inc_crate_name(&path)
                .map(|name| {
                    let count = seen_per_crate.entry(name.to_owned()).or_default();
                    let r = *count;
                    *count += 1;
                    r
                })
                .unwrap_or(0);
            let kept_for = if quick(&path) {
                STARTED_INCREMENTAL_KEPT_FOR
            } else if let Some(limit) = idle_inc_limit {
                limit.min(INCREMENTAL_KEPT_FOR)
            } else {
                INCREMENTAL_KEPT_FOR
            };
            let age = now.saturating_sub(at);
            if !over_count(rank, age) && age <= kept_for {
                continue;
            }
            let bytes = tree_bytes(&path);
            if !dry_run {
                // 删之前把最新的会话挪进库，留作别的副本的起点；挪不成也照删，
                // 只是少一个起点
                let rel = path.strip_prefix(build).ok();
                if let Some(to) = starts.zip(rel).and_then(|(s, rel)| make_start_dir(s, rel)) {
                    let _ = keep_newest(&path, &to);
                }
            }
            if !dry_run && remove_out_of_sight(&path).is_err() {
                continue;
            }
            out.bytes += bytes;
            out.incremental += 1;
        }
        if !dry_run {
            // 上次改了名没删完的残余
            let mut dirs = vec![
                profile.join("build"),
                profile.join("incremental"),
                profile.clone(),
            ];
            // 包目录；都不跟符号链接，链到别处的不碰
            if real_dir(&profile.join("build")) {
                dirs.extend(
                    fs::read_dir(profile.join("build"))
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| e.path()),
                );
            }
            dirs.retain(|d| real_dir(d));
            for d in dirs {
                for e in fs::read_dir(&d).into_iter().flatten().flatten() {
                    if e.file_name().to_string_lossy().starts_with(GONE) {
                        let _ = remove_tree(&e.path());
                    }
                }
            }
            // 单元都删了的包目录留空壳没用
            if let Ok(pkgs) = fs::read_dir(profile.join("build")) {
                for pkg in pkgs.flatten() {
                    let _ = fs::remove_dir(pkg.path());
                }
            }
        }
    }
    out
}

/// What clearing an idle build directory did, or would do.
#[derive(Debug, Default, PartialEq)]
pub struct Cleared {
    /// Profile directories something was removed from.
    pub profiles: usize,
    pub bytes: u64,
    /// Profile directories skipped while a build held them.
    pub busy: usize,
}

/// The directories of a profile directory that hold only what Cargo built.
const BUILT_DIRS: [&str; 4] = ["build", "deps", ".fingerprint", "incremental"];

/// Clears the build directory `build`, which has not built for more than
/// `max_idle` at `now`, or only counts what would go when `dry_run`: see the
/// module documentation. The registration in `checkout_file` is read again
/// holding each profile's locks, in case a build ran meanwhile.
pub fn clear_idle(
    build: &Path,
    now: u64,
    dry_run: bool,
    max_idle: u64,
    checkout_file: Option<&Path>,
) -> Cleared {
    let mut out = Cleared::default();
    for profile in profile_dirs(build) {
        let _locks = if dry_run {
            ProfileLocks(Vec::new())
        } else {
            match lock_profile(&profile) {
                Some(locks) => locks,
                None => {
                    out.busy += 1;
                    continue;
                }
            }
        };
        let still_idle = checkout_file.is_none_or(|file| {
            CheckoutUse::read_with_mtime(file)
                .is_some_and(|used| now.saturating_sub(used.last_build) > max_idle)
        });
        if !still_idle {
            continue;
        }
        let mut doomed: Vec<PathBuf> = BUILT_DIRS
            .iter()
            .map(|name| profile.join(name))
            .filter(|d| real_dir(d))
            .collect();
        doomed.extend(uplifted(&profile));
        let examples = profile.join("examples");
        if real_dir(&examples) {
            doomed.extend(uplifted(&examples));
        }
        let mut bytes = None;
        for path in doomed {
            let size = path_bytes(&path);
            if !dry_run && remove_path(&path).is_err() {
                continue;
            }
            *bytes.get_or_insert(0) += size;
        }
        if let Some(bytes) = bytes {
            out.profiles += 1;
            out.bytes += bytes;
        }
        if !dry_run {
            // 只剩空目录的 examples 不留
            let _ = fs::remove_dir(&examples);
        }
    }
    out
}

/// What Cargo put in `dir`, a profile directory or its `examples/`: each
/// dep-info file (`*.d`) and the outputs its first line names in `dir`, with
/// what comes beside them (`.dSYM`, `.pdb`, the import library of a DLL).
fn uplifted(dir: &Path) -> Vec<PathBuf> {
    let Ok(here) = dir.canonicalize() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.ends_with(".d") || !e.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Some(targets) = dep_info_targets(&e.path()) else {
            continue;
        };
        // 名字里的输出全在这个目录里才是 Cargo 放上来的；指向别处的不动
        let names: Option<Vec<String>> = targets
            .iter()
            .map(|t| {
                let t = Path::new(t);
                let parent = t.parent()?.canonicalize().ok()?;
                (parent == here)
                    .then(|| t.file_name()?.to_str().map(str::to_owned))
                    .flatten()
            })
            .collect();
        let Some(names) = names.filter(|n| !n.is_empty()) else {
            continue;
        };
        out.push(e.path());
        for n in names {
            for beside in companions(&n) {
                let p = dir.join(beside);
                if fs::symlink_metadata(&p).is_ok() {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// An output Cargo put up, and what comes beside it.
fn companions(name: &str) -> Vec<String> {
    let mut out = vec![name.to_owned(), format!("{name}.dSYM")];
    if let Some(stem) = name.strip_suffix(".dll") {
        out.extend([
            format!("lib{stem}.dll.a"),
            format!("{stem}.dll.lib"),
            format!("{stem}.dll.exp"),
            format!("{stem}.pdb"),
        ]);
    } else if let Some(stem) = name.strip_suffix(".exe") {
        out.push(format!("{stem}.pdb"));
    }
    out
}

/// The outputs the first line of the dep-info file `path` names, before its
/// `: ` (spaces in paths written `\ `).
fn dep_info_targets(path: &Path) -> Option<Vec<String>> {
    use std::io::BufRead;
    let mut line = String::new();
    io::BufReader::new(fs::File::open(path).ok()?)
        .read_line(&mut line)
        .ok()?;
    let mut targets = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            ':' if matches!(chars.peek(), Some(' ' | '\n' | '\r') | None) => {
                if !cur.is_empty() {
                    targets.push(cur);
                }
                return Some(targets);
            }
            ' ' => {
                if !cur.is_empty() {
                    targets.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    None
}

/// The bytes of a file, or of the files in a directory.
fn path_bytes(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => tree_bytes(path),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// Removes a file, or a directory once renamed out of sight.
fn remove_path(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        remove_out_of_sight(path)
    } else {
        fs::remove_file(path)
    }
}

/// Moves the newest finished session of the crate directory `from` into
/// `to`, when newer than every session there, then removes those.
fn keep_newest(from: &Path, to: &Path) -> io::Result<()> {
    let Some((session, at)) = newest_session(from) else {
        return Ok(());
    };
    let kept = finished_sessions(to);
    if kept.iter().any(|(_, t)| *t >= at) {
        return Ok(());
    }
    let name = session
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other("not a session"))?;
    let lock = lock_name(name).ok_or_else(|| io::Error::other("not a session"))?;
    // 库里已有同名的（克隆来的同一个会话）：不挪，免得盖掉它的锁文件
    if to.join(name).exists() || to.join(&lock).exists() {
        return Ok(());
    }
    fs::create_dir_all(to)?;
    // 锁文件先到、会话后到：起点只认带锁文件的会话，挪到一半的不会被拿去用
    fs::rename(from.join(&lock), to.join(&lock))?;
    if let Err(e) = fs::rename(&session, to.join(name)) {
        let _ = fs::rename(to.join(&lock), from.join(&lock));
        return Err(e);
    }
    for (old, _) in kept {
        remove_session(&old);
    }
    Ok(())
}

/// Removes a finished session others may be cloning: renamed out of their
/// sight first, so that none copies part of it (one copying it then fails),
/// then its lock file. When it cannot be renamed, both are left for the
/// next `gc`.
fn remove_session(session: &Path) {
    let lock = session
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(lock_name);
    let Some(dir) = session.parent() else {
        return;
    };
    let Ok(gone) = rename_out_of_sight(session) else {
        return;
    };
    if let Some(l) = lock {
        let _ = fs::remove_file(dir.join(l));
    }
    let _ = remove_tree(&gone);
}

/// Removes `path` after renaming it next to itself, to a name no build
/// looks for: a build copying from it then fails, instead of copying part
/// of it. When it cannot be renamed, it is left for the next `gc`.
fn remove_out_of_sight(path: &Path) -> io::Result<()> {
    remove_tree(&rename_out_of_sight(path)?)
}

/// What [`remove_out_of_sight`] names what it removes.
const GONE: &str = ".crateshare-gone-";

/// Makes the [`start_dir`] of `rel` in `starts` (`<store>/incremental/<rustc
/// key>`), each level of it in the store a directory of its own: none when
/// one is a link, which could lead out of the store.
fn make_start_dir(starts: &Path, rel: &Path) -> Option<PathBuf> {
    let to = start_dir(starts, rel)?;
    for d in [starts.parent()?, starts, &to] {
        match fs::create_dir(d) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
        if !real_dir(d) {
            return None;
        }
    }
    Some(to)
}

/// Whether `path` is a directory, not a link to one.
fn real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// Whether `name` is the lock file of a session, `s-<time>-<random>.lock`.
fn is_lock_file(name: &str) -> bool {
    name.strip_suffix(".lock")
        .is_some_and(|s| s.starts_with("s-") && s.matches('-').count() == 2)
}

/// Renames `path` next to itself, to a name no build looks for.
fn rename_out_of_sight(path: &Path) -> io::Result<PathBuf> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let gone = path.with_file_name(format!("{GONE}{}-{n}", std::process::id()));
    fs::rename(path, &gone)?;
    Ok(gone)
}

/// Removes from the store whose root is `store` the starts ([`STARTS`])
/// older than [`INCREMENTAL_KEPT_FOR`], those of rustc versions gone out of
/// use included, what earlier removals left, and those kept where earlier
/// versions did ([`OLD_STARTS`]). The number of sessions removed.
pub fn clean_starts(store: &Path, now: u64, dry_run: bool) -> usize {
    let mut removed = 0;
    if !dry_run {
        // 以前的版本放起点的地方：整个不要了（用它的版本只是少一次命中）；上次没删完的
        if real_dir(&store.join(OLD_STARTS)) {
            let _ = remove_out_of_sight(&store.join(OLD_STARTS));
        }
        for e in fs::read_dir(store).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with(GONE) {
                let _ = remove_tree(&e.path());
            }
        }
    }
    let incremental = store.join(STARTS);
    // <rustc 键>/<起点目录>/<会话>，层数固定；不跟符号链接，库外的不碰
    let real_dirs = |d: &Path| -> Vec<(PathBuf, String)> {
        if !real_dir(d) {
            return Vec::new();
        }
        fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| Some((e.path(), e.file_name().into_string().ok()?)))
            .collect()
    };
    for (key, _) in real_dirs(&incremental) {
        for (dir, name) in real_dirs(&key) {
            if is_start_dir(&name) {
                removed += clean_start(&dir, now, dry_run);
            } else if !dry_run {
                // 以前照构建目录的布局放的，或上次没删完的
                let _ = if name.starts_with(GONE) {
                    remove_tree(&dir)
                } else {
                    remove_out_of_sight(&dir)
                };
            }
        }
    }
    removed
}

/// [`clean_starts`] in a [`start_dir`].
fn clean_start(dir: &Path, now: u64, dry_run: bool) -> usize {
    let mut removed = 0;
    for (session, _) in finished_sessions(dir) {
        let old = modified(&session).is_some_and(|t| now.saturating_sub(t) > INCREMENTAL_KEPT_FOR);
        if !old {
            continue;
        }
        removed += 1;
        if !dry_run {
            remove_session(&session);
        }
    }
    if dry_run {
        return removed;
    }
    let entries: Vec<(String, bool)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let is_dir = e.file_type().ok()?.is_dir();
            Some((e.file_name().into_string().ok()?, is_dir))
        })
        .collect();
    // 上次没删完的：改了名的残余、没有会话的锁文件、没有锁文件的会话（库里没有 rustc 在写）
    for (n, is_dir) in &entries {
        let path = dir.join(n);
        if n.starts_with(GONE) {
            let _ = remove_tree(&path);
        } else if let Some(session) = n.strip_suffix(".lock").filter(|_| is_lock_file(n)) {
            let prefix = format!("{session}-");
            let has_session = entries
                .iter()
                .any(|(m, _)| m.starts_with(&prefix) && !m.ends_with(".lock"));
            if !has_session {
                let _ = fs::remove_file(&path);
            }
        } else if *is_dir && lock_name(n).is_some_and(|l| !dir.join(l).exists()) {
            let _ = remove_out_of_sight(&path);
        }
    }
    // 空了的起点目录不留
    let _ = fs::remove_dir(dir);
    removed
}

/// Cleans the shared incremental cache directories in `store` (`shared-incremental/`):
/// removes, within each profile bucket, those beyond what a crate may keep (see
/// [`over_count`]) and any older than [`INCREMENTAL_KEPT_FOR`].
/// Directories locked by a running rustc or holding a recent `-working` session
/// are skipped. Returns the number of crate cache directories removed.
pub fn clean_shared_incremental(store: &Path, now: u64, dry_run: bool) -> usize {
    let root = store.join(SHARED);
    if !real_dir(&root) {
        return 0;
    }
    let mut removed = 0;
    let real_subdirs = |d: &Path| -> Vec<PathBuf> {
        if !real_dir(d) {
            return Vec::new();
        }
        fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect()
    };
    for rustc_dir in real_subdirs(&root) {
        for profile_bucket in real_subdirs(&rustc_dir) {
            if verify_shared_bucket(store, &profile_bucket).is_none() {
                continue;
            }
            // dry_run 必须保持严格只读（不创建任何锁文件或锁目录）；真正清理时拿位于
            // shared-incremental 目录之外的桶独占锁，覆盖整个桶的清理周期
            let _bucket_lock = if dry_run {
                if is_shared_bucket_locked_readonly(store, &profile_bucket) {
                    continue;
                }
                None
            } else {
                match try_lock_shared_bucket_exclusive(store, &profile_bucket) {
                    Ok(Some(lock)) => Some(lock),
                    _ => continue,
                }
            };
            let mut dirs: Vec<(PathBuf, u64)> = Vec::new();
            for entry in fs::read_dir(&profile_bucket)
                .into_iter()
                .flatten()
                .flatten()
            {
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with(GONE) {
                    if !dry_run {
                        let _ = remove_tree(&path);
                    }
                    continue;
                }
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                if let Some(at) = newest_inc_modified(&path) {
                    dirs.push((path, at));
                }
            }
            dirs.sort_by(|(pa, ta), (pb, tb)| tb.cmp(ta).then_with(|| pa.cmp(pb)));
            let mut seen_per_crate: BTreeMap<String, usize> = BTreeMap::new();
            for (path, at) in dirs {
                let rank = inc_crate_name(&path)
                    .map(|name| {
                        let count = seen_per_crate.entry(name.to_owned()).or_default();
                        let r = *count;
                        *count += 1;
                        r
                    })
                    .unwrap_or(0);
                let age = now.saturating_sub(at);
                if !over_count(rank, age) && age <= INCREMENTAL_KEPT_FOR {
                    continue;
                }
                if shared_inc_busy(&path, now) {
                    continue;
                }
                if dry_run || remove_out_of_sight(&path).is_ok() {
                    removed += 1;
                }
            }
            if !dry_run {
                let _ = fs::remove_dir(&profile_bucket);
            }
        }
        if !dry_run {
            let _ = fs::remove_dir(&rustc_dir);
        }
    }
    removed
}

/// Whether the incremental cache directory ranked `rank` among those of its
/// crate, the most recently used being 0, last used `age` seconds ago, is one
/// too many.
fn over_count(rank: usize, age: u64) -> bool {
    // 只按份数砍会删掉正在轮换的：清理每隔几次构建就跑，下一条命令要用的那份刚好没了，
    // 等于从头编
    let keep = if age <= IN_ROTATION_FOR {
        KEEP_IN_ROTATION
    } else {
        KEEP_INCREMENTAL
    };
    rank >= keep
}

/// Crate name prefix of an incremental directory `<crate>-<stable_id>`.
fn inc_crate_name(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()?
        .rsplit_once('-')
        .filter(|(name, hash)| !name.is_empty() && !hash.is_empty())
        .map(|(name, _)| name)
}

/// Latest modification time of an incremental crate directory or any of its
/// direct session subdirectories (rustc updates session directories when writing).
fn newest_inc_modified(dir: &Path) -> Option<u64> {
    let mut best = modified(dir)?;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if let Some(t) = modified(&entry.path()) {
                best = best.max(t);
            }
        }
    }
    Some(best)
}

/// Whether a shared incremental crate directory appears to be in use by a
/// running rustc (locked session file or recent `-working` session dir).
fn shared_inc_busy(dir: &Path, now: u64) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        if name.ends_with("-working")
            && modified(&path).is_some_and(|t| now.saturating_sub(t) <= WORKING_GRACE)
        {
            return true;
        }
        if is_lock_file(&name) {
            let Ok(file) = fs::OpenOptions::new().write(true).open(&path) else {
                return true;
            };
            if file.try_lock().is_err() {
                return true;
            }
            // 只是看看忙不忙：显式放开，免得别的线程正在起的子进程带着它，挡住 rustc
            let _ = file.unlock();
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Unit,
    Incremental,
    OldLayout,
}

/// The profile directories of `build`: those holding a lock file of Cargo,
/// directly or under a target's directory.
fn profile_dirs(build: &Path) -> Vec<PathBuf> {
    let is_profile =
        |d: &Path| d.join(".cargo-build-lock").is_file() || d.join(".cargo-lock").is_file();
    let mut out = Vec::new();
    for e in fs::read_dir(build).into_iter().flatten().flatten() {
        let dir = e.path();
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if is_profile(&dir) {
            out.push(dir);
            continue;
        }
        for f in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let sub = f.path();
            if f.file_type().is_ok_and(|t| t.is_dir()) && is_profile(&sub) {
                out.push(sub);
            }
        }
    }
    out.sort();
    out
}

/// Cargo's lock files of a profile, held; released explicitly when dropped.
/// Closing them is not enough: a process another thread is starting holds a
/// copy of every open file until it runs its program, and the lock with it.
struct ProfileLocks(Vec<fs::File>);

impl Drop for ProfileLocks {
    fn drop(&mut self) {
        for file in &self.0 {
            let _ = file.unlock();
        }
    }
}

/// Takes, without waiting, every lock file of Cargo in `profile`; `None`
/// when a build holds one.
fn lock_profile(profile: &Path) -> Option<ProfileLocks> {
    // 中途拿不到时已拿到的也经 Drop 显式放开
    let mut locks = ProfileLocks(Vec::new());
    for name in [".cargo-build-lock", ".cargo-lock"] {
        let path = profile.join(name);
        if !path.is_file() {
            continue;
        }
        let file = fs::OpenOptions::new().write(true).open(&path).ok()?;
        file.try_lock().ok()?;
        locks.0.push(file);
    }
    Some(locks)
}

/// What `gc` may remove in `profile`, by kind.
fn candidates(profile: &Path) -> Vec<(PathBuf, Kind)> {
    let mut out = Vec::new();
    let gone = |e: &fs::DirEntry| e.file_name().to_string_lossy().starts_with(GONE);
    // build/、incremental/ 链到别处的不碰
    let build = Some(profile.join("build")).filter(|d| real_dir(d));
    let incremental = Some(profile.join("incremental")).filter(|d| real_dir(d));
    for e in build
        .and_then(|d| fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .flatten()
    {
        if !e.file_type().is_ok_and(|t| t.is_dir()) || gone(&e) {
            continue;
        }
        let name = e.file_name();
        if old_layout_name(&name.to_string_lossy()) {
            out.push((e.path(), Kind::OldLayout));
            continue;
        }
        // 新布局：build/<包>/<单元哈希>/
        for unit in fs::read_dir(e.path()).into_iter().flatten().flatten() {
            if unit.file_type().is_ok_and(|t| t.is_dir()) && !gone(&unit) {
                out.push((unit.path(), Kind::Unit));
            }
        }
    }
    for e in incremental
        .and_then(|d| fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .flatten()
    {
        if e.file_type().is_ok_and(|t| t.is_dir()) && !gone(&e) {
            out.push((e.path(), Kind::Incremental));
        }
    }
    for name in ["deps", ".fingerprint"] {
        let dir = profile.join(name);
        if dir.is_dir() {
            out.push((dir, Kind::OldLayout));
        }
    }
    out
}

/// Removes, or counts when `dry_run`, the object files rustc left beside
/// the libraries in `out`, a unit's output directory, and their size. Not
/// those of a unit that also links a dynamic library, or a program: its
/// debug info names them.
fn loose_objects(out: &Path, dry_run: bool) -> (usize, u64) {
    let Ok(list) = fs::read_dir(out) else {
        return (0, 0);
    };
    let names: Vec<String> = list
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let linked = [".dylib", ".so", ".dll"];
    if names
        .iter()
        .any(|n| linked.iter().any(|ext| n.ends_with(ext)))
    {
        return (0, 0);
    }
    let prefixes: Vec<String> = names
        .iter()
        .filter_map(|n| {
            Some(format!(
                "{}.",
                n.strip_prefix("lib")?.strip_suffix(".rlib")?
            ))
        })
        .collect();
    let (mut n, mut bytes) = (0, 0);
    for name in &names {
        if !name.ends_with(".rcgu.o") || !prefixes.iter().any(|p| name.starts_with(p.as_str())) {
            continue;
        }
        let path = out.join(name);
        let size = fs::symlink_metadata(&path).map_or(0, |m| m.len());
        if dry_run || fs::remove_file(&path).is_ok() {
            n += 1;
            bytes += size;
        }
    }
    (n, bytes)
}

/// Whether a directory under `build/` is named as the old layout names
/// them: `<package>-<16 hex digits>`.
fn old_layout_name(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(pkg, hash)| {
        !pkg.is_empty() && hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use filetime::{FileTime, set_file_mtime};

    fn age(path: &Path, now: u64, days: u64) {
        let t = FileTime::from_unix_time((now - days * DAY) as i64, 0);
        set_file_mtime(path, t).unwrap();
    }

    #[test]
    fn unused_units_caches_and_old_layout_go() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path();
        let p = build.join("release");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join(".cargo-build-lock"), b"").unwrap();
        let now = crate::gc::now();
        let mk = |rel: &str, days: u64| {
            let d = p.join(rel);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("f"), b"12345").unwrap();
            age(&d, now, days);
        };
        mk("build/foo/1111111111111111", 1);
        mk("build/foo/2222222222222222", 9);
        mk("build/bar-0123456789abcdef", 9);
        mk("incremental/foo-abc", 9);
        mk("incremental/foo-def", 20);
        mk("deps", 9);
        mk(".fingerprint", 2);

        let preview = clean(build, &[], now, true, None);
        assert_eq!(
            (preview.units, preview.incremental, preview.old_layout),
            (1, 1, 2)
        );
        assert!(p.join("build/foo/2222222222222222").exists());

        let done = clean(build, &[], now, false, None);
        assert_eq!(done, preview);
        assert!(p.join("build/foo/1111111111111111").exists());
        assert!(!p.join("build/foo/2222222222222222").exists());
        assert!(!p.join("build/bar-0123456789abcdef").exists());
        assert!(p.join("incremental/foo-abc").exists());
        assert!(!p.join("incremental/foo-def").exists());
        assert!(!p.join("deps").exists());
        assert!(p.join(".fingerprint").exists());
    }

    #[test]
    fn objects_left_beside_libraries_go() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path();
        let p = build.join("debug");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join(".cargo-build-lock"), b"").unwrap();
        let unit = |rel: &str, files: &[&str]| {
            let out = p.join(rel).join("out");
            fs::create_dir_all(&out).unwrap();
            for f in files {
                fs::write(out.join(f), b"1234").unwrap();
            }
            out
        };
        let lib = unit(
            "build/foo/1111111111111111",
            &[
                "libfoo-1111111111111111.rlib",
                "foo-1111111111111111.a.rcgu.o",
                "foo-1111111111111111.b.rcgu.o",
                "other.c.rcgu.o",
            ],
        );
        // 程序和动态库的调试信息指向旁边的目标文件：不动
        let bin = unit("build/app/2222222222222222", &["app", "app.d.rcgu.o"]);
        let dylib = unit(
            "build/bar/3333333333333333",
            &["libbar.rlib", "libbar.dylib", "bar.e.rcgu.o"],
        );
        let names = |d: &Path| {
            let mut v: Vec<_> = fs::read_dir(d)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        };
        let now = crate::gc::now();
        let preview = clean(build, &[], now, true, None);
        assert_eq!((preview.objects, preview.bytes), (2, 8));
        assert_eq!(names(&lib).len(), 4);
        let done = clean(build, &[], now, false, None);
        assert_eq!(done, preview);
        assert_eq!(
            names(&lib),
            ["libfoo-1111111111111111.rlib", "other.c.rcgu.o"]
        );
        assert_eq!(names(&bin).len(), 2);
        assert_eq!(names(&dylib).len(), 3);
    }

    #[test]
    fn private_profiles_keep_units_longer_and_busy_ones_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path();
        let now = crate::gc::now();
        for profile in ["dist", "release"] {
            let p = build.join(profile);
            let d = p.join("build/foo/1111111111111111");
            fs::create_dir_all(&d).unwrap();
            fs::write(p.join(".cargo-build-lock"), b"").unwrap();
            age(&d, now, 9);
        }
        // release 正在被一个构建占着
        let held = fs::OpenOptions::new()
            .write(true)
            .open(build.join("release/.cargo-build-lock"))
            .unwrap();
        held.lock().unwrap();
        let done = clean(build, &["dist".to_owned()], now, false, None);
        assert_eq!((done.units, done.busy), (0, 1));
        assert!(build.join("dist/build/foo/1111111111111111").exists());
        assert!(build.join("release/build/foo/1111111111111111").exists());
    }

    #[test]
    fn idle_started_caches_go_into_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("target");
        let starts = dir.path().join("store/incremental-starts/k");
        let p = build.join("debug");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join(".cargo-build-lock"), b"").unwrap();
        let now = crate::gc::now();
        let session = |crate_dir: &Path, name: &str, secs_ago: u64| {
            let s = crate_dir.join(format!("s-{name}-r-h"));
            fs::create_dir_all(&s).unwrap();
            fs::write(s.join("dep-graph.bin"), name).unwrap();
            fs::write(crate_dir.join(format!("s-{name}-r.lock")), b"").unwrap();
            let t = FileTime::from_unix_time((now - secs_ago) as i64, 0);
            set_file_mtime(&s, t).unwrap();
            set_file_mtime(crate_dir, t).unwrap();
        };
        let inc = p.join("incremental");
        // 库里的起点：每个 crate 目录一层，名字是编码后的相对路径
        let kept = |rel: &str| start_dir(&starts, Path::new(rel)).unwrap();
        // foo：这里的比库里的新，挪进库、换掉旧的；bar：库里的更新，这里的直接删；
        // baz：刚编过，留着
        session(&kept("debug/incremental/foo-1"), "old", 3600);
        session(&inc.join("foo-1"), "new", 1200);
        session(&kept("debug/incremental/bar-2"), "kept", 600);
        session(&inc.join("bar-2"), "older", 1800);
        session(&inc.join("baz-3"), "now", 60);
        // qux 不是从别处起步的（没记在清单里）：照旧两周
        session(&inc.join("qux-4"), "own", 1800);
        crateshare_store::incremental::update_started(
            &build,
            &[
                "debug/incremental/foo",
                "debug/incremental/bar",
                "debug/incremental/baz",
            ]
            .map(|c| (format!("{c}\tlib"), true))
            .into(),
        )
        .unwrap();
        // 不用起点的构建目录：照旧两周
        let plain = clean(&build, &[], now, true, None);
        assert_eq!(plain.incremental, 0);
        let done = clean(&build, &[], now, false, Some(&starts));
        assert_eq!(done.incremental, 2);
        assert!(!inc.join("foo-1").exists() && !inc.join("bar-2").exists());
        assert!(inc.join("baz-3/s-now-r-h").exists());
        assert!(inc.join("qux-4/s-own-r-h").exists());
        // 删掉的都先改了名：目录里不留任何改名后的残余
        assert!(fs::read_dir(&inc).unwrap().flatten().all(|e| {
            !e.file_name()
                .to_string_lossy()
                .starts_with(".crateshare-gone")
        }));
        let names = |d: &Path| -> Vec<String> {
            let mut v: Vec<String> = fs::read_dir(d)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        };
        let foo = kept("debug/incremental/foo-1");
        let bar = kept("debug/incremental/bar-2");
        assert_eq!(names(&foo), ["s-new-r-h", "s-new-r.lock"]);
        assert_eq!(names(&bar), ["s-kept-r-h", "s-kept-r.lock"]);
        // 带目标、名叫 incremental 的档位；名字像会话的档位；名叫 s 的 crate：层数固定，
        // 都认得出
        let zed = kept("aarch64-apple-darwin/incremental/incremental/zed-6");
        let odd = kept("s-p-r-h/incremental/s-5");
        session(&zed, "t", 3600);
        session(&odd, "p", 3600);
        // 以前照构建目录布局放的：清掉；以前的版本放起点的地方整个清掉
        session(&starts.join("debug/incremental/old-7"), "o", 60);
        let old_root = dir
            .path()
            .join("store/incremental/k/debug/incremental/foo-1");
        session(&old_root, "o", 60);
        // 链到库外的目录：不跟进去，也不往里写
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join(".crateshare-gone-9-9")).unwrap();
        #[cfg(unix)]
        {
            let link = kept("debug/incremental/link-8");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            fs::create_dir_all(p.join("build")).unwrap();
            std::os::unix::fs::symlink(&outside, p.join("build/link")).unwrap();
            // 构建目录里 link-8 闲置了：它的起点目录是个链接，不挪进去
            session(&inc.join("link-8"), "l", 1800);
            crateshare_store::incremental::update_started(
                &build,
                &[("debug/incremental/link\tlib".to_owned(), true)].into(),
            )
            .unwrap();
        }
        // 上次没删完的：改了名的残余、没有会话的锁文件、没有锁文件的会话
        fs::create_dir_all(bar.join(".crateshare-gone-1-1/x")).unwrap();
        fs::write(bar.join("s-orphan-r.lock"), b"").unwrap();
        fs::create_dir_all(bar.join("s-unlocked-r-h")).unwrap();
        fs::create_dir_all(inc.join(".crateshare-gone-2-2/s-a-b-c")).unwrap();
        clean(&build, &[], now, false, Some(&starts));
        assert!(!inc.join(".crateshare-gone-2-2").exists());
        assert!(!inc.join("link-8").exists());
        assert_eq!(names(&outside), [".crateshare-gone-9-9"]);
        // 库里的起点两周后过期
        assert_eq!(clean_starts(&dir.path().join("store"), now, false), 0);
        assert_eq!(names(&bar), ["s-kept-r-h", "s-kept-r.lock"]);
        assert!(!starts.join("debug").exists());
        assert!(!dir.path().join("store/incremental").exists());
        assert!(
            fs::read_dir(dir.path().join("store"))
                .unwrap()
                .flatten()
                .all(|e| {
                    !e.file_name()
                        .to_string_lossy()
                        .starts_with(".crateshare-gone")
                })
        );
        assert_eq!(names(&outside), [".crateshare-gone-9-9"]);
        let later = now + INCREMENTAL_KEPT_FOR + 3600;
        assert_eq!(clean_starts(&dir.path().join("store"), later, true), 4);
        assert_eq!(clean_starts(&dir.path().join("store"), later, false), 4);
        for d in [&foo, &bar, &zed, &odd] {
            assert!(!d.exists());
        }
        assert_eq!(names(&outside), [".crateshare-gone-9-9"]);
    }

    #[test]
    fn incremental_dirs_are_capped_per_crate() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("target");
        let p = build.join("release");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join(".cargo-build-lock"), b"").unwrap();
        let now = crate::gc::now();
        // 同一个 crate 堆了 5 份增量目录，都在 14 天内，一天没用的只排进前 2 份才留
        let old = [DAY + 500, DAY + 400, DAY + 300, 200, 100];
        for (i, secs_ago) in old.into_iter().enumerate() {
            let c = p.join(format!("incremental/app-h{i}"));
            let s = c.join(format!("s-t{i}-r-h"));
            fs::create_dir_all(&s).unwrap();
            fs::write(s.join("dep-graph.bin"), b"data").unwrap();
            let t = FileTime::from_unix_time((now - secs_ago) as i64, 0);
            set_file_mtime(&s, t).unwrap();
            set_file_mtime(&c, t).unwrap();
        }
        // 另一个 crate 只有 2 份：全留
        for (i, secs_ago) in [600, 50].into_iter().enumerate() {
            let c = p.join(format!("incremental/core-h{i}"));
            fs::create_dir_all(&c).unwrap();
            let t = FileTime::from_unix_time((now - secs_ago) as i64, 0);
            set_file_mtime(&c, t).unwrap();
        }
        let done = clean(&build, &[], now, false, None);
        assert_eq!(done.incremental, 3);
        assert!(!p.join("incremental/app-h0").exists());
        assert!(!p.join("incremental/app-h1").exists());
        assert!(!p.join("incremental/app-h2").exists());
        assert!(p.join("incremental/app-h3").exists());
        assert!(p.join("incremental/app-h4").exists());
        assert!(p.join("incremental/core-h0").exists());
        assert!(p.join("incremental/core-h1").exists());
    }

    #[test]
    fn incremental_dirs_in_rotation_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("target");
        fs::create_dir_all(build.join("debug")).unwrap();
        fs::write(build.join("debug/.cargo-build-lock"), b"").unwrap();
        let store = dir.path().join("v4");
        let now = crate::gc::now();
        // 同一个 crate 今天轮着用了 18 份：留最近 16 份，两处一样
        let places = [
            build.join("debug/incremental"),
            store.join(SHARED).join("k1").join("debug%2Fincremental"),
        ];
        for place in &places {
            for i in 0..18 {
                let c = place.join(format!("app-h{i}"));
                fs::create_dir_all(&c).unwrap();
                let t = FileTime::from_unix_time((now - 60 * (i + 1)) as i64, 0);
                set_file_mtime(&c, t).unwrap();
            }
        }
        assert_eq!(clean(&build, &[], now, false, None).incremental, 2);
        assert_eq!(clean_shared_incremental(&store, now, false), 2);
        for place in &places {
            assert!(place.join("app-h15").exists());
            assert!(!place.join("app-h16").exists());
            assert!(!place.join("app-h17").exists());
        }
    }

    #[test]
    fn shared_incremental_dirs_are_capped_and_skip_locked() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("v4");
        fs::create_dir_all(&store).unwrap();
        let bucket = store.join(SHARED).join("k1").join("debug%2Fincremental");
        let now = crate::gc::now();
        for (i, secs_ago) in [DAY + 500, DAY + 400, DAY + 300, 100]
            .into_iter()
            .enumerate()
        {
            let c = bucket.join(format!("app-h{i}"));
            let s = c.join(format!("s-t{i}-r-h"));
            fs::create_dir_all(&s).unwrap();
            fs::write(c.join(format!("s-t{i}-r.lock")), b"").unwrap();
            let t = FileTime::from_unix_time((now - secs_ago) as i64, 0);
            set_file_mtime(&s, t).unwrap();
            set_file_mtime(&c, t).unwrap();
        }
        // 预览模式（dry_run）不得创建任何锁文件或锁目录
        assert_eq!(clean_shared_incremental(&store, now, true), 2);
        assert!(
            !dir.path()
                .join(crateshare_store::incremental::SHARED_ROOT_LOCK)
                .exists()
        );
        assert!(
            !store
                .join(crateshare_store::incremental::SHARED_LOCKS)
                .exists()
        );

        // 最旧的 app-h0 正被 rustc 锁住：跳过它，只删 app-h1
        let held = fs::OpenOptions::new()
            .write(true)
            .open(bucket.join("app-h0/s-t0-r.lock"))
            .unwrap();
        held.lock().unwrap();
        let removed = clean_shared_incremental(&store, now, false);
        assert_eq!(removed, 1);
        assert!(bucket.join("app-h0").exists());
        assert!(!bucket.join("app-h1").exists());
        assert!(bucket.join("app-h2").exists());
        assert!(bucket.join("app-h3").exists());
        drop(held);
        // 别的并行测试线程 fork 出子进程到 exec 之间可能短暂继承该锁：重试等待释放
        let mut freed = 0;
        for _ in 0..100 {
            freed = clean_shared_incremental(&store, now, false);
            if freed == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(freed, 1);
        assert!(!bucket.join("app-h0").exists());
    }

    #[test]
    fn shared_incremental_skips_bucket_while_shared_lease_held() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("v4");
        fs::create_dir_all(&store).unwrap();
        let bucket = crateshare_store::incremental::ensure_shared_dir(
            &store,
            "k1",
            Path::new("debug/incremental"),
        )
        .unwrap();
        let now = crate::gc::now();
        for (i, secs_ago) in [DAY + 500, DAY + 400, DAY + 300, 100]
            .into_iter()
            .enumerate()
        {
            let c = bucket.join(format!("app-h{i}"));
            let s = c.join(format!("s-t{i}-r-h"));
            fs::create_dir_all(&s).unwrap();
            let t = FileTime::from_unix_time((now - secs_ago) as i64, 0);
            set_file_mtime(&s, t).unwrap();
            set_file_mtime(&c, t).unwrap();
        }
        let lease =
            crateshare_store::incremental::lock_shared_bucket_shared(&store, &bucket).unwrap();
        assert_eq!(clean_shared_incremental(&store, now, true), 0);
        assert_eq!(clean_shared_incremental(&store, now, false), 0);
        assert!(bucket.join("app-h0").exists());
        assert!(bucket.join("app-h1").exists());
        drop(lease);
        let mut freed = 0;
        for _ in 0..100 {
            freed = clean_shared_incremental(&store, now, false);
            if freed == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(freed, 2);
        assert!(!bucket.join("app-h0").exists());
        assert!(!bucket.join("app-h1").exists());
        assert!(bucket.join("app-h2").exists());
        assert!(bucket.join("app-h3").exists());
    }

    #[test]
    fn idle_checkout_drops_incremental_after_one_day_unless_wrapper_protected() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("target");
        let inc = build.join("debug/incremental/foo-1/s-0-a");
        let unit = build.join("debug/build/foo/u1/out");
        fs::create_dir_all(&inc).unwrap();
        fs::create_dir_all(&unit).unwrap();
        fs::write(build.join("debug/.cargo-build-lock"), b"").unwrap();
        fs::write(inc.join("dep-graph.bin"), b"graph").unwrap();
        fs::write(unit.join("libfoo.rlib"), b"lib").unwrap();

        let now = 1_000 * DAY;
        age(&inc.join("dep-graph.bin"), now, 2);
        age(&inc, now, 2);
        age(inc.parent().unwrap(), now, 2);
        age(&build.join("debug/build/foo/u1"), now, 2);

        // 2 天未构建的闲置副本：超过 24 小时的本地增量被回收，但 2 天内的构建单元完好保留
        let reg = dir.path().join("checkout.json");
        let old_use = CheckoutUse {
            build_dir: build.to_string_lossy().into_owned(),
            last_build: now - 2 * DAY,
            ..CheckoutUse::default()
        };
        fs::write(&reg, serde_json::to_vec(&old_use).unwrap()).unwrap();
        age(&reg, now, 2);
        let cleaned = clean_checkout(&build, &[], now, false, None, Some(DAY), Some(&reg));
        assert_eq!(cleaned.incremental, 1);
        assert_eq!(cleaned.units, 0);
        assert!(!inc.exists());
        assert!(unit.join("libfoo.rlib").exists());

        // 若全 fresh 构建仅通过 Store::touch 更新了登记文件 mtime（未重写 JSON 里的
        // last_build），锁内复核必须合并 mtime 而不误早收
        let inc_fresh = build.join("debug/incremental/baz-1/s-0-c");
        fs::create_dir_all(&inc_fresh).unwrap();
        fs::write(inc_fresh.join("dep-graph.bin"), b"graph").unwrap();
        age(&inc_fresh.join("dep-graph.bin"), now, 2);
        age(&inc_fresh, now, 2);
        age(inc_fresh.parent().unwrap(), now, 2);
        // JSON 内容仍保留 2 天前的旧 last_build，仅模拟 touch 刷新文件 mtime 到 60 秒前
        let touched = filetime::FileTime::from_unix_time((now - 60) as i64, 0);
        filetime::set_file_mtime(&reg, touched).unwrap();
        let active_res = clean_checkout(&build, &[], now, false, None, Some(DAY), Some(&reg));
        assert_eq!(active_res.incremental, 0);
        assert!(inc_fresh.exists());

        // 若有近期 wrapper 构建记录（*\t<t>\t0），两周内不早收
        let inc2 = build.join("debug/incremental/bar-1/s-0-b");
        fs::create_dir_all(&inc2).unwrap();
        fs::write(inc2.join("dep-graph.bin"), b"graph").unwrap();
        age(&inc2.join("dep-graph.bin"), now, 2);
        age(&inc2, now, 2);
        age(inc2.parent().unwrap(), now, 2);
        fs::create_dir_all(build.join("crateshare")).unwrap();
        fs::write(
            build.join("crateshare/started-incremental"),
            format!("*\t{}\t0\n", now - DAY),
        )
        .unwrap();
        fs::write(&reg, serde_json::to_vec(&old_use).unwrap()).unwrap();
        age(&reg, now, 2);
        let kept = clean_checkout(&build, &[], now, false, None, Some(DAY), Some(&reg));
        assert_eq!(kept.incremental, 0);
        assert!(inc2.exists());
    }

    #[test]
    fn idle_build_directories_lose_what_cargo_built_only() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("target");
        let now = 1_000 * DAY;
        let write = |rel: &str, text: &str| {
            let p = build.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, text).unwrap();
        };
        let dep_info = |profile: &str, name: &str| {
            let at = build.join(profile).canonicalize().unwrap().join(name);
            format!("{}: /src/main.rs\n\n/src/main.rs:\n", at.display())
        };
        for profile in ["release", "x86_64-pc-windows-gnu/release"] {
            write(&format!("{profile}/.cargo-build-lock"), "");
            write(
                &format!("{profile}/build/app/1111111111111111/out/app-1111"),
                "program",
            );
            write(
                &format!("{profile}/incremental/app-1/s-1-a/dep-graph.bin"),
                "graph",
            );
            // 测试自己写进档位目录的东西
            write(&format!("{profile}/trouble-plugin/x"), "kept");
        }
        write("release/deps/old", "old layout");
        write("release/.fingerprint/old", "old layout");
        write("release/app", "program");
        write("release/app.d", &dep_info("release", "app"));
        write("release/libapp.rlib", "rlib");
        write("release/libapp.d", &dep_info("release", "libapp.rlib"));
        write("release/examples/proto", "example");
        write(
            "release/examples/proto.d",
            &dep_info("release/examples", "proto"),
        );
        // 没有 dep-info 认领的：别人放的，不动
        write("release/examples/proto_copy", "copied by hand");
        let win = "x86_64-pc-windows-gnu/release";
        write(&format!("{win}/plugin.dll"), "dll");
        write(&format!("{win}/libplugin.dll.a"), "import library");
        write(&format!("{win}/plugin.d"), &dep_info(win, "plugin.dll"));
        // 构建目录顶上测试写的目录
        write("walk_live/frame.png", "kept");
        let reg = dir.path().join("checkout.json");
        let used = |last_build| CheckoutUse {
            build_dir: build.to_string_lossy().into_owned(),
            last_build,
            ..CheckoutUse::default()
        };
        let register = |last_build: u64| {
            fs::write(&reg, serde_json::to_vec(&used(last_build)).unwrap()).unwrap();
            let t = FileTime::from_unix_time(last_build as i64, 0);
            set_file_mtime(&reg, t).unwrap();
        };
        // 登记说刚构建过：锁里再看一次，不清
        register(now - 60);
        assert_eq!(
            clear_idle(&build, now, false, DAY, Some(&reg)),
            Cleared::default()
        );
        register(now - 2 * DAY);
        let preview = clear_idle(&build, now, true, DAY, Some(&reg));
        assert_eq!(preview.profiles, 2);
        assert!(build.join("release/app").exists());
        // 正在构建的档位跳过
        let held = fs::OpenOptions::new()
            .write(true)
            .open(build.join(win).join(".cargo-build-lock"))
            .unwrap();
        held.lock().unwrap();
        let done = clear_idle(&build, now, false, DAY, Some(&reg));
        assert_eq!((done.profiles, done.busy), (1, 1));
        assert!(build.join(win).join("plugin.dll").exists());
        drop(held);
        let mut rest = Cleared::default();
        for _ in 0..100 {
            rest = clear_idle(&build, now, false, DAY, Some(&reg));
            if rest.busy == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!((rest.profiles, rest.busy), (1, 0));
        let mut left: Vec<String> = Vec::new();
        let mut stack = vec![build.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    let rel = e
                        .path()
                        .strip_prefix(&build)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    left.push(rel.replace('\\', "/"));
                }
            }
        }
        left.sort();
        assert_eq!(
            left,
            [
                "release/.cargo-build-lock",
                "release/examples/proto_copy",
                "release/trouble-plugin/x",
                "walk_live/frame.png",
                "x86_64-pc-windows-gnu/release/.cargo-build-lock",
                "x86_64-pc-windows-gnu/release/trouble-plugin/x",
            ]
        );
    }

    #[test]
    fn old_layout_names() {
        assert!(old_layout_name("serde-0123456789abcdef"));
        assert!(!old_layout_name("serde"));
        assert!(!old_layout_name("serde-json"));
        assert!(!old_layout_name("-0123456789abcdef"));
    }
}
