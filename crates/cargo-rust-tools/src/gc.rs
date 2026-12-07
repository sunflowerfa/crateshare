//! `cargo rust gc`: cleans the store.
//!
//! Removing an entry never touches the outputs of a checkout, which are
//! copies: it only keeps other checkouts from restoring it.
//!
//! Builds that share units register their build directory, with the entries
//! it uses, when they end, and mark the entries they restore, and when they
//! start the entries their build directory uses, as used. The
//! entries of the build directories in use are kept: those that exist and
//! built in the last week, and those whose state cannot be told (a volume
//! that is not mounted, an error reading it) for a month. So are the entries
//! used in the last hour, which builds running now may be restoring. The
//! entries only build directories that are gone used are removed at once, as
//! are those no build directory uses and nothing used for a month. Above the
//! size limit (`cargo-rust.max-size`, or `--max`), the least recently used of
//! the other entries are removed; when the entries kept alone are above it,
//! nothing of theirs is removed. When a registration cannot be read, nothing
//! is removed. Stores of older formats are listed, and only removed when
//! asked (`--old-formats`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cargo_rust_store::{CheckoutUse, Entry, Store};

use crate::{Result, remove_tree, size};

const HOUR: u64 = 60 * 60;
pub(crate) const DAY: u64 = 24 * HOUR;
/// How long a build directory that does not build stays in use.
const IN_USE_FOR: u64 = 7 * DAY;
/// How long a build directory whose state cannot be told stays in use.
const UNKNOWN_KEPT_FOR: u64 = 30 * DAY;
/// How long an entry no build directory uses is kept.
const UNUSED_KEPT_FOR: u64 = 30 * DAY;
/// How long an entry used is never removed: builds may be restoring it.
const RECENT: u64 = HOUR;

/// An entry of the store.
pub struct EntryInfo {
    /// Relative to the store's root, as [`CheckoutUse`] lists it.
    pub rel: String,
    pub bytes: u64,
    /// When it was last stored or restored, in seconds since the Unix epoch.
    pub used_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckoutState {
    /// Exists and built recently.
    InUse,
    /// Exists, but has not built for a while.
    Idle,
    /// Removed from a volume that is mounted.
    Gone,
    /// Cannot be told: on a volume that is not mounted, or unreadable.
    Unknown,
}

pub struct CheckoutInfo {
    pub file: PathBuf,
    pub used: CheckoutUse,
    pub state: CheckoutState,
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Entries only build directories that are gone used, relative to the
    /// store's root.
    pub remove_gone: Vec<String>,
    /// Other entries to remove: unused for long, or above the limit.
    pub remove_other: Vec<String>,
    /// Registrations of build directories that are gone.
    pub forget: Vec<PathBuf>,
    pub removed_bytes: u64,
    pub kept_bytes: u64,
    /// The bytes of the entries kept, when they alone are above the limit.
    pub over_limit: Option<u64>,
}

/// What to remove at `now`, see the module documentation.
pub fn plan(entries: &[EntryInfo], checkouts: &[CheckoutInfo], max: Option<u64>, now: u64) -> Plan {
    let mut used_by_live = BTreeSet::new();
    let mut protected = BTreeSet::new();
    let mut last_used: BTreeMap<&str, u64> = BTreeMap::new();
    let mut used_by_gone = BTreeSet::new();
    for c in checkouts {
        if c.state == CheckoutState::Gone {
            used_by_gone.extend(c.used.entries.iter().map(String::as_str));
            continue;
        }
        let keep = match c.state {
            CheckoutState::InUse => true,
            CheckoutState::Unknown => now.saturating_sub(c.used.last_build) <= UNKNOWN_KEPT_FOR,
            _ => false,
        };
        for e in &c.used.entries {
            used_by_live.insert(e.as_str());
            let t = last_used.entry(e).or_default();
            *t = (*t).max(c.used.last_build);
            if keep {
                protected.insert(e.as_str());
            }
        }
    }
    let mut out = Plan::default();
    let mut candidates = Vec::new();
    for e in entries {
        let rel = e.rel.as_str();
        let when = last_used.get(rel).copied().unwrap_or(0).max(e.used_at);
        let recent = now.saturating_sub(e.used_at) <= RECENT;
        if !recent && !used_by_live.contains(rel) {
            if used_by_gone.contains(rel) {
                out.remove_gone.push(e.rel.clone());
                out.removed_bytes += e.bytes;
                continue;
            }
            if now.saturating_sub(when) > UNUSED_KEPT_FOR {
                out.remove_other.push(e.rel.clone());
                out.removed_bytes += e.bytes;
                continue;
            }
        }
        out.kept_bytes += e.bytes;
        if !protected.contains(rel) && !recent {
            candidates.push((when, e));
        }
    }
    // 已删副本的条目都处理掉了（别的副本在用、这次回收、或者已经不在库里）才注销它，
    // 否则下次还要按已删副本回收剩下的
    let existing: BTreeSet<&str> = entries.iter().map(|e| e.rel.as_str()).collect();
    let removing: BTreeSet<&str> = out.remove_gone.iter().map(String::as_str).collect();
    out.forget = checkouts
        .iter()
        .filter(|c| c.state == CheckoutState::Gone)
        .filter(|c| {
            c.used.entries.iter().all(|e| {
                let e = e.as_str();
                !existing.contains(e) || used_by_live.contains(e) || removing.contains(e)
            })
        })
        .map(|c| c.file.clone())
        .collect();
    let Some(max) = max else {
        return out;
    };
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.rel.cmp(&b.1.rel)));
    for (_, e) in candidates {
        if out.kept_bytes <= max {
            break;
        }
        out.remove_other.push(e.rel.clone());
        out.removed_bytes += e.bytes;
        out.kept_bytes -= e.bytes;
    }
    if out.kept_bytes > max {
        out.over_limit = Some(out.kept_bytes);
    }
    out
}

/// Runs `cargo rust gc` on the store in `dir`, then on the build
/// directories registered in it (see [`crate::builds`]); `old_formats`
/// removes the stores of older formats too.
pub fn gc(
    dir: &Path,
    max: Option<u64>,
    dry_run: bool,
    auto: bool,
    old_formats: bool,
    private_profiles: &[String],
) -> Result<()> {
    let say = |msg: String| {
        if !auto {
            println!("{msg}");
        }
    };
    if auto {
        lower_priority();
    }
    let now = now();
    // 只看已有的库，不新建任何东西
    let opened = Store::open_existing(dir).map_err(|e| {
        format!(
            "cannot read the store in `{}`, nothing was removed: {e}",
            dir.display()
        )
    })?;
    let Some(store) = opened else {
        list_or_remove_old_formats(dir, dry_run, old_formats, false, &say)?;
        say(format!("{} is empty", dir.display()));
        return Ok(());
    };
    // 同一时间只跑一个：每天的自动清理可能由几个构建同时触发。锁放在库目录这一级，
    // 只有旧格式库时也锁得住；预览不加锁、不写任何文件
    let _gc_lock = if dry_run {
        None
    } else {
        match lock_gc(dir)? {
            Some(lock) => Some(lock),
            None => {
                say("another `cargo rust gc` is running".to_owned());
                return Ok(());
            }
        }
    };
    let Some(registered) = store.checkouts() else {
        // 有登记读不出来：不知道哪些条目在用，这次什么都不删
        eprintln_warning(&format!(
            "cannot read the registrations in `{}`; nothing was removed",
            store.root().join("checkouts").display()
        ));
        return Ok(());
    };
    list_or_remove_old_formats(dir, dry_run, old_formats, true, &say)?;
    let entries = list_entries(&store);
    let checkouts = registered
        .into_iter()
        .map(|(file, used)| {
            let state = checkout_state(&used, store.root(), now);
            CheckoutInfo { file, used, state }
        })
        .collect::<Vec<_>>();
    let plan = plan(&entries, &checkouts, max, now);

    let count = |s| checkouts.iter().filter(|c| c.state == s).count();
    say(format!(
        "{}: {} entries ({}); {} build directories registered: {} in use, {} idle, {} gone, \
         {} that cannot be told",
        dir.display(),
        entries.len(),
        size(plan.kept_bytes + plan.removed_bytes),
        checkouts.len(),
        count(CheckoutState::InUse),
        count(CheckoutState::Idle),
        count(CheckoutState::Gone),
        count(CheckoutState::Unknown),
    ));
    if dry_run {
        say(format!(
            "would remove {} entries ({})",
            plan.remove_gone.len() + plan.remove_other.len(),
            size(plan.removed_bytes)
        ));
        clean_builds(&checkouts, private_profiles, now, true, &say);
        return Ok(());
    }

    let (mut removed, mut removed_bytes, mut skipped) = (0, 0, 0);
    let mut all_gone_removed = true;
    let gone = plan.remove_gone.iter().map(|r| (r, true));
    let other = plan.remove_other.iter().map(|r| (r, false));
    for (rel, of_gone) in gone.chain(other) {
        match remove_entry(&store, rel, now) {
            Ok(Some(bytes)) => {
                removed += 1;
                removed_bytes += bytes;
            }
            Ok(None) => {
                skipped += 1;
                all_gone_removed &= !of_gone;
            }
            Err(e) => {
                say(format!("cannot remove `{rel}`: {e}"));
                all_gone_removed &= !of_gone;
            }
        }
    }
    // 已删副本的条目都删掉了才注销它们，没删成的下次还按已删副本回收；
    // 注销前再看一眼：同一个构建目录可能已经重新建起来、重新登记了
    if all_gone_removed {
        for file in &plan.forget {
            let again = CheckoutUse::read(file);
            if again.is_some_and(|u| checkout_state(&u, store.root(), now) == CheckoutState::Gone) {
                let _ = fs::remove_file(file);
            }
        }
    }
    clean_tmp(&store, now);
    let _ = fs::write(store.root().join("gc-stamp"), b"");
    say(format!(
        "removed {removed} entries ({}){}",
        size(removed_bytes),
        if skipped > 0 {
            format!(", skipped {skipped} in use by builds")
        } else {
            String::new()
        }
    ));
    if let Some(bytes) = plan.over_limit {
        // 保留的条目本身就超了上限：不删，只提醒
        eprintln_warning(&format!(
            "the entries kept take {}, more than the limit; nothing of theirs was removed",
            size(bytes)
        ));
    }
    clean_builds(&checkouts, private_profiles, now, false, &say);
    Ok(())
}

/// Cleans the build directories still there, see [`crate::builds`].
fn clean_builds(
    checkouts: &[CheckoutInfo],
    private_profiles: &[String],
    now: u64,
    dry_run: bool,
    say: &dyn Fn(String),
) {
    for c in checkouts {
        if !matches!(c.state, CheckoutState::InUse | CheckoutState::Idle) {
            continue;
        }
        let build = Path::new(&c.used.build_dir);
        let done = crate::builds::clean(build, private_profiles, now, dry_run);
        if done.units + done.incremental + done.old_layout == 0 && done.busy == 0 {
            continue;
        }
        say(format!(
            "{}: {} {} unit directories, {} incremental caches and {} directories of the old \
             layout ({}, part of it shared with the store){}",
            build.display(),
            if dry_run { "would remove" } else { "removed" },
            done.units,
            done.incremental,
            done.old_layout,
            size(done.bytes),
            if done.busy > 0 {
                format!("; {} profiles skipped while building", done.busy)
            } else {
                String::new()
            }
        ));
    }
}

#[allow(clippy::print_stderr, reason = "a command line tool reporting")]
fn eprintln_warning(msg: &str) {
    eprintln!("warning: {msg}");
}

pub(crate) fn now() -> u64 {
    secs(SystemTime::now())
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// When `path` was last modified, in seconds since the Unix epoch.
pub(crate) fn modified(path: &Path) -> Option<u64> {
    fs::metadata(path).and_then(|m| m.modified()).ok().map(secs)
}

/// Every entry of the store, with its size and when it was last used.
fn list_entries(store: &Store) -> Vec<EntryInfo> {
    let mut out = Vec::new();
    let Ok(prefixes) = fs::read_dir(store.root().join("units")) else {
        return out;
    };
    for prefix in prefixes.flatten() {
        let Ok(units) = fs::read_dir(prefix.path()) else {
            continue;
        };
        for unit in units.flatten() {
            let Ok(list) = fs::read_dir(unit.path().join("entries")) else {
                continue;
            };
            for entry in list.flatten() {
                let dir = entry.path();
                let Some(rel) = store.relative(&dir) else {
                    continue;
                };
                // 恢复时会刷新条目目录的修改时间；清单读不出来的条目只看目录时间
                let built_at = Entry::load(&dir).map_or(0, |e| e.manifest.provenance.built_at);
                out.push(EntryInfo {
                    rel,
                    bytes: tree_bytes(&dir),
                    used_at: modified(&dir).unwrap_or(0).max(built_at),
                });
            }
        }
    }
    out
}

pub(crate) fn tree_bytes(dir: &Path) -> u64 {
    let mut bytes = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(list) = fs::read_dir(&d) else {
            continue;
        };
        for e in list.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => bytes += m.len(),
                Err(_) => {}
            }
        }
    }
    bytes
}

/// Whether a registered build directory is in use, idle, gone, or cannot
/// be told. Gone only when it is reported missing, and the nearest directory
/// above it that exists is on the volume it was registered on (or, for
/// registrations without one, the store's): a volume not mounted, or an
/// error reading, is not taken for a removal.
pub(crate) fn checkout_state(used: &CheckoutUse, store_root: &Path, now: u64) -> CheckoutState {
    let build = Path::new(&used.build_dir);
    match fs::metadata(build) {
        // 同一路径上出现的是另一块卷上的目录（原来的盘掉了）：看不出来
        Ok(m) if m.is_dir() && !same_registered_volume(&m, used) => {
            return CheckoutState::Unknown;
        }
        Ok(m) if m.is_dir() => {
            return if now.saturating_sub(used.last_build) <= IN_USE_FOR {
                CheckoutState::InUse
            } else {
                CheckoutState::Idle
            };
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => return CheckoutState::Unknown,
    }
    for above in build.ancestors().skip(1) {
        match fs::metadata(above) {
            Ok(m) if m.is_dir() => {
                return if on_registered_volume(&m, above, used, store_root) {
                    CheckoutState::Gone
                } else {
                    CheckoutState::Unknown
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return CheckoutState::Unknown,
        }
    }
    CheckoutState::Unknown
}

/// Whether an existing build directory is on the volume it was registered
/// on, where volumes are numbered.
#[cfg(unix)]
fn same_registered_volume(found: &fs::Metadata, used: &CheckoutUse) -> bool {
    use std::os::unix::fs::MetadataExt;
    used.volume.is_none_or(|v| v == found.dev())
}

#[cfg(not(unix))]
fn same_registered_volume(_found: &fs::Metadata, _used: &CheckoutUse) -> bool {
    true
}

#[cfg(unix)]
fn on_registered_volume(
    found: &fs::Metadata,
    _above: &Path,
    used: &CheckoutUse,
    store_root: &Path,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let registered = match used.volume {
        Some(v) => v,
        None => match fs::metadata(store_root) {
            Ok(m) => m.dev(),
            Err(_) => return false,
        },
    };
    found.dev() == registered
}

/// Without volume numbers: gone only when the checkout itself is still there
/// and only its build directory inside it was removed.
#[cfg(not(unix))]
fn on_registered_volume(
    _found: &fs::Metadata,
    above: &Path,
    used: &CheckoutUse,
    _store_root: &Path,
) -> bool {
    let checkout = Path::new(&used.checkout);
    Path::new(&used.build_dir).starts_with(checkout) && above.starts_with(checkout)
}

/// Removes an entry, unless a build holds its unit or used it since the
/// plan: `None` then. `Some` with the bytes removed.
fn remove_entry(store: &Store, rel: &str, planned_at: u64) -> io::Result<Option<u64>> {
    let dir = store.root().join(rel);
    let Some(unit) = dir.parent().and_then(Path::parent) else {
        return Ok(None);
    };
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(unit.join("lock"))?;
    // 锁不上（被占用或文件系统不支持）就不删
    if lock.try_lock().is_err() {
        return Ok(None);
    }
    // 计划之后又被恢复过：正在用，留着
    if modified(&dir).is_some_and(|t| t + RECENT >= planned_at) {
        return Ok(None);
    }
    let bytes = tree_bytes(&dir);
    // 先挪进 tmp/ 再删：别的构建要么看到完整的条目，要么看不到
    let doomed = store.root().join("tmp").join(format!(
        "gc-{}-{}",
        std::process::id(),
        rel.replace('/', "-")
    ));
    fs::rename(&dir, &doomed)?;
    remove_tree(&doomed)?;
    let entries = unit.join("entries");
    if fs::read_dir(&entries).is_ok_and(|mut d| d.next().is_none()) {
        let _ = fs::remove_dir(&entries);
    }
    Ok(Some(bytes))
}

/// Takes the lock of `gc` in the store directory: `None` when another
/// `gc` holds it.
fn lock_gc(dir: &Path) -> Result<Option<fs::File>> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("gc.lock"))
        .map_err(|e| e.to_string())?;
    Ok(lock.try_lock().is_ok().then_some(lock))
}

/// Lists the stores of older formats in `dir`, or removes them when asked
/// and not previewing, holding the lock of `gc` (taken here unless
/// `locked`).
fn list_or_remove_old_formats(
    dir: &Path,
    dry_run: bool,
    remove: bool,
    locked: bool,
    say: &dyn Fn(String),
) -> Result<()> {
    let old = older_formats(dir);
    if old.is_empty() {
        return Ok(());
    }
    if !remove || dry_run {
        for path in old {
            say(format!(
                "`{}` is a store of an older format, never read again; remove it with \
                 `cargo rust gc --old-formats`",
                path.display()
            ));
        }
        return Ok(());
    }
    // 同一进程里再锁同一个文件也会失败：调用方拿着锁时不再拿
    let _lock = if locked {
        None
    } else {
        match lock_gc(dir)? {
            Some(lock) => Some(lock),
            None => {
                say("another `cargo rust gc` is running".to_owned());
                return Ok(());
            }
        }
    };
    for path in old {
        match remove_tree(&path) {
            Ok(()) => say(format!(
                "removed the store of an older format, `{}`",
                path.display()
            )),
            Err(e) => say(format!("cannot remove `{}`: {e}", path.display())),
        }
    }
    Ok(())
}

/// The stores of older formats in `dir`: directories `v<N>` holding only
/// what a store holds.
fn older_formats(dir: &Path) -> Vec<PathBuf> {
    const STORE_NAMES: [&str; 6] = ["units", "tmp", "id", "checkouts", "gc-stamp", "gc.lock"];
    let Ok(list) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in list.flatten() {
        let path = e.path();
        let older = e
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix('v'))
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v < cargo_rust_store::FORMAT);
        if !older || !path.join("units").is_dir() {
            continue;
        }
        let only_store = fs::read_dir(&path).is_ok_and(|l| {
            l.flatten().all(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| STORE_NAMES.contains(&n))
            })
        });
        if only_store {
            out.push(path);
        }
    }
    out
}

/// Removes what interrupted builds left in `tmp/` more than a day ago.
fn clean_tmp(store: &Store, now: u64) {
    let Ok(list) = fs::read_dir(store.root().join("tmp")) else {
        return;
    };
    for e in list.flatten() {
        if modified(&e.path()).is_some_and(|t| now.saturating_sub(t) > DAY) {
            let _ = remove_tree(&e.path());
        }
    }
}

#[cfg(unix)]
pub(crate) fn lower_priority() {
    // SAFETY: a libc call on the current process.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

#[cfg(not(unix))]
pub(crate) fn lower_priority() {}

/// Parses a size like `40GB`, `512MB` or `1.5TB` (powers of 1024).
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().ok()?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        _ => return None,
    };
    Some((num * mult as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000 * DAY;

    fn entry(rel: &str, bytes: u64, used_at: u64) -> EntryInfo {
        EntryInfo {
            rel: rel.into(),
            bytes,
            used_at,
        }
    }

    fn checkout(state: CheckoutState, last_build: u64, entries: &[&str]) -> CheckoutInfo {
        CheckoutInfo {
            file: PathBuf::from(format!("{state:?}-{last_build}.json")),
            used: CheckoutUse {
                last_build,
                entries: entries.iter().map(|e| e.to_string()).collect(),
                ..CheckoutUse::default()
            },
            state,
        }
    }

    #[test]
    fn gone_checkouts_free_what_only_they_used() {
        let old = NOW - DAY;
        let entries = [
            entry("a", 10, old),
            entry("b", 10, old),
            entry("c", 10, old),
            entry("fresh", 10, NOW - 60),
        ];
        let checkouts = [
            checkout(CheckoutState::Gone, old, &["a", "b", "fresh"]),
            checkout(CheckoutState::InUse, NOW, &["b"]),
        ];
        let p = plan(&entries, &checkouts, None, NOW);
        // 刚用过的条目（可能正在被恢复）不删，已删副本的登记也留着，下次再回收
        assert_eq!(p.remove_gone, ["a"]);
        assert!(p.remove_other.is_empty());
        assert!(p.forget.is_empty());
        assert_eq!((p.removed_bytes, p.kept_bytes), (10, 30));
        let later = plan(&entries[..3], &checkouts, None, NOW);
        assert_eq!(later.forget.len(), 1);
    }

    #[test]
    fn the_limit_removes_the_least_recently_used_not_kept() {
        let entries = [
            entry("unknown", 10, NOW - 10 * DAY),
            entry("idle", 10, NOW - 10 * DAY),
            entry("used", 10, NOW - 10 * DAY),
            entry("new", 10, NOW - 2 * DAY),
        ];
        let checkouts = [
            checkout(CheckoutState::Idle, NOW - 9 * DAY, &["idle"]),
            checkout(CheckoutState::InUse, NOW, &["used"]),
            checkout(CheckoutState::Unknown, NOW - 10 * DAY, &["unknown"]),
        ];
        // 状态看不出的副本一个月内保留；先删 idle（9 天前），再删 new（2 天前）
        let p = plan(&entries, &checkouts, Some(20), NOW);
        assert_eq!(p.remove_other, ["idle", "new"]);
        assert_eq!(p.over_limit, None);
        let p = plan(&entries, &checkouts, Some(10), NOW);
        assert_eq!(p.remove_other, ["idle", "new"]);
        assert_eq!(p.over_limit, Some(20));
    }

    #[test]
    fn unknown_checkouts_and_unused_entries_expire() {
        let entries = [
            entry("lost", 10, NOW - 40 * DAY),
            entry("orphan", 10, NOW - 40 * DAY),
            entry("orphan-new", 10, NOW - 2 * DAY),
        ];
        let checkouts = [checkout(CheckoutState::Unknown, NOW - 40 * DAY, &["lost"])];
        let p = plan(&entries, &checkouts, None, NOW);
        // 没有登记引用、一个月没用的条目不设上限也回收；登记了的只在超上限时回收
        assert_eq!(p.remove_other, ["orphan"]);
        let p = plan(&entries, &checkouts, Some(10), NOW);
        assert_eq!(p.remove_other, ["orphan", "lost"]);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("40GB"), Some(40 << 30));
        assert_eq!(parse_size("1.5 TB"), Some(3 << 39));
        assert_eq!(parse_size("512mb"), Some(512 << 20));
        assert_eq!(parse_size("10"), Some(10));
        assert_eq!(parse_size("ten"), None);
    }
}
