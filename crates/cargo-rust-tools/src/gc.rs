//! `cargo rust gc`: cleans the store.
//!
//! The entries the checkouts in use need are kept: those of every build
//! directory that still exists and built in the last week, or whose volume
//! is not mounted. The entries only build directories that are gone used
//! are removed at once. Above the size limit (`cargo-rust.max-size`, or
//! `--max`), the least recently used of the other entries are removed; when
//! the entries in use alone are above it, nothing of theirs is removed.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cargo_rust_store::{CheckoutUse, Entry, Store};

use crate::{Result, remove_tree, size};

/// How long a build directory that does not build stays in use.
const IN_USE_FOR: u64 = 7 * 24 * 60 * 60;

/// An entry of the store.
pub struct EntryInfo {
    /// Relative to the store's root, as [`CheckoutUse`] lists it.
    pub rel: String,
    pub bytes: u64,
    /// When it was stored, in seconds since the Unix epoch.
    pub built_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckoutState {
    /// Exists and built recently.
    InUse,
    /// Exists, but has not built for a while.
    Idle,
    /// Removed, on a volume that is mounted.
    Gone,
    /// On a volume that is not mounted: may come back.
    Unmounted,
}

pub struct CheckoutInfo {
    pub file: PathBuf,
    pub used: CheckoutUse,
    pub state: CheckoutState,
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Entries to remove, relative to the store's root.
    pub remove: Vec<String>,
    /// Registrations of build directories that are gone.
    pub forget: Vec<PathBuf>,
    pub removed_bytes: u64,
    pub kept_bytes: u64,
    /// The bytes of the entries in use, when they alone are above the limit.
    pub over_limit: Option<u64>,
}

/// What to remove, see the module documentation.
pub fn plan(entries: &[EntryInfo], checkouts: &[CheckoutInfo], max: Option<u64>) -> Plan {
    let mut kept_by_live = BTreeSet::new();
    let mut protected = BTreeSet::new();
    let mut last_used: BTreeMap<&str, u64> = BTreeMap::new();
    let mut used_by_gone = BTreeSet::new();
    let mut forget = Vec::new();
    for c in checkouts {
        if c.state == CheckoutState::Gone {
            used_by_gone.extend(c.used.entries.iter().map(String::as_str));
            forget.push(c.file.clone());
            continue;
        }
        for e in &c.used.entries {
            kept_by_live.insert(e.as_str());
            let t = last_used.entry(e).or_default();
            *t = (*t).max(c.used.last_build);
            if matches!(c.state, CheckoutState::InUse | CheckoutState::Unmounted) {
                protected.insert(e.as_str());
            }
        }
    }
    let mut out = Plan {
        forget,
        ..Plan::default()
    };
    let mut candidates = Vec::new();
    for e in entries {
        let rel = e.rel.as_str();
        if used_by_gone.contains(rel) && !kept_by_live.contains(rel) {
            out.remove.push(e.rel.clone());
            out.removed_bytes += e.bytes;
            continue;
        }
        out.kept_bytes += e.bytes;
        if !protected.contains(rel) {
            let when = last_used.get(rel).copied().unwrap_or(e.built_at);
            candidates.push((when, e));
        }
    }
    let Some(max) = max else {
        return out;
    };
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.rel.cmp(&b.1.rel)));
    for (_, e) in candidates {
        if out.kept_bytes <= max {
            break;
        }
        out.remove.push(e.rel.clone());
        out.removed_bytes += e.bytes;
        out.kept_bytes -= e.bytes;
    }
    if out.kept_bytes > max {
        out.over_limit = Some(out.kept_bytes);
    }
    out
}

/// Runs `cargo rust gc` on the store in `dir`.
pub fn gc(dir: &Path, max: Option<u64>, dry_run: bool, auto: bool) -> Result<()> {
    let say = |msg: String| {
        if !auto {
            println!("{msg}");
        }
    };
    if auto {
        lower_priority();
    }
    if !dry_run {
        remove_old_formats(dir, &say);
    }
    let root = dir.join(format!("v{}", cargo_rust_store::FORMAT));
    if !root.exists() {
        say(format!("{} is empty", dir.display()));
        return Ok(());
    }
    let store = Store::open(dir).map_err(|e| format!("cannot open `{}`: {e}", dir.display()))?;
    let now = now();
    let entries = list_entries(&store);
    let checkouts = store
        .checkouts()
        .into_iter()
        .map(|(file, used)| {
            let state = checkout_state(&used, store.root(), now);
            CheckoutInfo { file, used, state }
        })
        .collect::<Vec<_>>();
    let plan = plan(&entries, &checkouts, max);

    let in_use = checkouts
        .iter()
        .filter(|c| c.state == CheckoutState::InUse)
        .count();
    say(format!(
        "{}: {} entries ({}); {} build directories registered, {in_use} in use, {} gone",
        dir.display(),
        entries.len(),
        size(plan.kept_bytes + plan.removed_bytes),
        checkouts.len(),
        plan.forget.len()
    ));
    if dry_run {
        say(format!(
            "would remove {} entries ({})",
            plan.remove.len(),
            size(plan.removed_bytes)
        ));
        return Ok(());
    }

    let (mut removed, mut busy) = (0, 0);
    for rel in &plan.remove {
        match remove_entry(&store, rel) {
            Ok(true) => removed += 1,
            Ok(false) => busy += 1,
            Err(e) => say(format!("cannot remove `{rel}`: {e}")),
        }
    }
    for file in &plan.forget {
        let _ = fs::remove_file(file);
    }
    clean_tmp(&store, now);
    let _ = fs::write(store.root().join("gc-stamp"), b"");
    say(format!(
        "removed {removed} entries ({}){}",
        size(plan.removed_bytes),
        if busy > 0 {
            format!(", skipped {busy} being built")
        } else {
            String::new()
        }
    ));
    if let Some(bytes) = plan.over_limit {
        // 在用的条目本身就超了上限：不删，只提醒
        eprintln_warning(&format!(
            "the entries in use take {}, more than the limit; nothing of theirs was removed",
            size(bytes)
        ));
    }
    Ok(())
}

#[allow(clippy::print_stderr, reason = "a command line tool reporting")]
fn eprintln_warning(msg: &str) {
    eprintln!("warning: {msg}");
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Every entry of the store, with its size and when it was stored.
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
                // 清单读不出来的条目不会被用到：照样算进来，按最老的处理
                let built_at = Entry::load(&dir).map_or(0, |e| e.manifest.provenance.built_at);
                out.push(EntryInfo {
                    rel,
                    bytes: tree_bytes(&dir),
                    built_at,
                });
            }
        }
    }
    out
}

fn tree_bytes(dir: &Path) -> u64 {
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

/// Whether a registered build directory is in use, idle, gone, or on a
/// volume that is not mounted.
fn checkout_state(used: &CheckoutUse, store_root: &Path, now: u64) -> CheckoutState {
    let build = Path::new(&used.build_dir);
    if build.exists() {
        return if now.saturating_sub(used.last_build) <= IN_USE_FOR {
            CheckoutState::InUse
        } else {
            CheckoutState::Idle
        };
    }
    // 只有确定和共享库在同一卷上、卷又挂着时才算删掉了：外置盘掉线时不误删
    if same_volume(build, store_root) {
        CheckoutState::Gone
    } else {
        CheckoutState::Unmounted
    }
}

/// Whether the nearest existing directory above `path` is on the same
/// volume as `other`.
#[cfg(unix)]
fn same_volume(path: &Path, other: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(existing) = path.ancestors().find(|p| p.exists()) else {
        return false;
    };
    match (fs::metadata(existing), fs::metadata(other)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && existing.parent().is_some(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_volume(path: &Path, other: &Path) -> bool {
    let drive = |p: &Path| {
        p.components()
            .next()
            .map(|c| c.as_os_str().to_ascii_lowercase())
    };
    path.ancestors().nth(1).is_some_and(Path::exists) && drive(path) == drive(other)
}

/// Removes an entry, unless a build holds its unit. `false` if it is held.
fn remove_entry(store: &Store, rel: &str) -> io::Result<bool> {
    let dir = store.root().join(rel);
    let Some(unit) = dir.parent().and_then(Path::parent) else {
        return Ok(false);
    };
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(unit.join("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(false),
        // 不支持锁的文件系统：条目不原地改，正在恢复它的构建只会退回去编译
        Err(fs::TryLockError::Error(_)) => {}
    }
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
    Ok(true)
}

/// Removes the stores of older formats, which are never read again.
fn remove_old_formats(dir: &Path, say: &dyn Fn(String)) {
    let Ok(list) = fs::read_dir(dir) else {
        return;
    };
    for e in list.flatten() {
        let name = e.file_name();
        let old = name
            .to_str()
            .and_then(|n| n.strip_prefix('v'))
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v < cargo_rust_store::FORMAT);
        if old && e.path().is_dir() {
            match remove_tree(&e.path()) {
                Ok(()) => say(format!(
                    "removed the store of an older format, `{}`",
                    e.path().display()
                )),
                Err(err) => say(format!("cannot remove `{}`: {err}", e.path().display())),
            }
        }
    }
}

/// Removes what interrupted builds left in `tmp/` more than a day ago.
fn clean_tmp(store: &Store, now: u64) {
    let Ok(list) = fs::read_dir(store.root().join("tmp")) else {
        return;
    };
    for e in list.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .is_some_and(|t| {
                now.saturating_sub(t.as_secs()) > Duration::from_secs(86_400).as_secs()
            });
        if old {
            let _ = remove_tree(&e.path());
        }
    }
}

#[cfg(unix)]
fn lower_priority() {
    // SAFETY: a libc call on the current process.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

#[cfg(not(unix))]
fn lower_priority() {}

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

    fn entry(rel: &str, bytes: u64, built_at: u64) -> EntryInfo {
        EntryInfo {
            rel: rel.into(),
            bytes,
            built_at,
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
        let entries = [entry("a", 10, 1), entry("b", 10, 1), entry("c", 10, 1)];
        let checkouts = [
            checkout(CheckoutState::Gone, 5, &["a", "b"]),
            checkout(CheckoutState::InUse, 5, &["b"]),
        ];
        let p = plan(&entries, &checkouts, None);
        assert_eq!(p.remove, ["a"]);
        assert_eq!(p.forget.len(), 1);
        assert_eq!((p.removed_bytes, p.kept_bytes), (10, 20));
    }

    #[test]
    fn the_limit_removes_the_least_recently_used_not_in_use() {
        let entries = [
            entry("old", 10, 1),
            entry("idle", 10, 1),
            entry("used", 10, 1),
            entry("new", 10, 50),
        ];
        let checkouts = [
            checkout(CheckoutState::Idle, 20, &["idle"]),
            checkout(CheckoutState::InUse, 100, &["used"]),
            checkout(CheckoutState::Unmounted, 1, &["old"]),
        ];
        // old 在没挂载的卷上的副本里：保留；先删 idle（20），再删 new（50）
        let p = plan(&entries, &checkouts, Some(20));
        assert_eq!(p.remove, ["idle", "new"]);
        assert_eq!(p.over_limit, None);
        let p = plan(&entries, &checkouts, Some(10));
        assert_eq!(p.remove, ["idle", "new"]);
        assert_eq!(p.over_limit, Some(20));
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
