//! Cleaning the build directories registered in the store, the second half
//! of `cargo rust gc`.
//!
//! Each build marks the directory of every unit of its graph used, fresh or
//! not (the new layout gives each unit its own directory). In each profile
//! directory of a build directory still there, `gc` removes:
//!
//! - unit directories no build used for a week (a month in private
//!   profiles, which are never restored from the store);
//! - incremental caches rustc did not touch for two weeks;
//! - what the old layout of Cargo left (`deps`, `.fingerprint`, build
//!   script directories named `<package>-<hash>`), unused for a week.
//!
//! A unit removed is restored from the store, or compiled, when a build
//! needs it again. A profile directory is skipped while any Cargo holds it:
//! `gc` takes both the lock Cargo takes now (`.cargo-build-lock`) and the one
//! older Cargo takes (`.cargo-lock`), without waiting.

use std::fs;
use std::path::{Path, PathBuf};

use crate::gc::{DAY, modified, tree_bytes};
use crate::remove_tree;

const UNIT_KEPT_FOR: u64 = 7 * DAY;
const PRIVATE_UNIT_KEPT_FOR: u64 = 30 * DAY;
const INCREMENTAL_KEPT_FOR: u64 = 14 * DAY;
const OLD_LAYOUT_KEPT_FOR: u64 = 7 * DAY;

/// What cleaning a build directory found or did.
#[derive(Debug, Default, PartialEq)]
pub struct Cleaned {
    pub units: usize,
    pub incremental: usize,
    pub old_layout: usize,
    pub bytes: u64,
    /// Profile directories skipped while a build held them.
    pub busy: usize,
}

/// Cleans the build directory `build` at `now`, or only counts what would
/// go when `dry_run`.
pub fn clean(build: &Path, private_profiles: &[String], now: u64, dry_run: bool) -> Cleaned {
    let mut out = Cleaned::default();
    for profile in profile_dirs(build) {
        let _locks = if dry_run {
            Vec::new()
        } else {
            match lock_profile(&profile) {
                Some(locks) => locks,
                None => {
                    out.busy += 1;
                    continue;
                }
            }
        };
        let private = profile
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| private_profiles.iter().any(|p| p == n));
        let unit_age = if private {
            PRIVATE_UNIT_KEPT_FOR
        } else {
            UNIT_KEPT_FOR
        };
        for (path, kind) in candidates(&profile) {
            let kept_for = match kind {
                Kind::Unit => unit_age,
                Kind::Incremental => INCREMENTAL_KEPT_FOR,
                Kind::OldLayout => OLD_LAYOUT_KEPT_FOR,
            };
            let Some(at) = modified(&path) else {
                continue;
            };
            if now.saturating_sub(at) <= kept_for {
                continue;
            }
            let bytes = tree_bytes(&path);
            if !dry_run && remove_tree(&path).is_err() {
                continue;
            }
            out.bytes += bytes;
            match kind {
                Kind::Unit => out.units += 1,
                Kind::Incremental => out.incremental += 1,
                Kind::OldLayout => out.old_layout += 1,
            }
        }
        if !dry_run {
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

/// Takes, without waiting, every lock file of Cargo in `profile`; `None`
/// when a build holds one.
fn lock_profile(profile: &Path) -> Option<Vec<fs::File>> {
    let mut locks = Vec::new();
    for name in [".cargo-build-lock", ".cargo-lock"] {
        let path = profile.join(name);
        if !path.is_file() {
            continue;
        }
        let file = fs::OpenOptions::new().write(true).open(&path).ok()?;
        file.try_lock().ok()?;
        locks.push(file);
    }
    Some(locks)
}

/// What `gc` may remove in `profile`, by kind.
fn candidates(profile: &Path) -> Vec<(PathBuf, Kind)> {
    let mut out = Vec::new();
    for e in fs::read_dir(profile.join("build"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = e.file_name();
        if old_layout_name(&name.to_string_lossy()) {
            out.push((e.path(), Kind::OldLayout));
            continue;
        }
        // 新布局：build/<包>/<单元哈希>/
        for unit in fs::read_dir(e.path()).into_iter().flatten().flatten() {
            if unit.file_type().is_ok_and(|t| t.is_dir()) {
                out.push((unit.path(), Kind::Unit));
            }
        }
    }
    for e in fs::read_dir(profile.join("incremental"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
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

        let preview = clean(build, &[], now, true);
        assert_eq!(
            (preview.units, preview.incremental, preview.old_layout),
            (1, 1, 2)
        );
        assert!(p.join("build/foo/2222222222222222").exists());

        let done = clean(build, &[], now, false);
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
        let done = clean(build, &["dist".to_owned()], now, false);
        assert_eq!((done.units, done.busy), (0, 1));
        assert!(build.join("dist/build/foo/1111111111111111").exists());
        assert!(build.join("release/build/foo/1111111111111111").exists());
    }

    #[test]
    fn old_layout_names() {
        assert!(old_layout_name("serde-0123456789abcdef"));
        assert!(!old_layout_name("serde"));
        assert!(!old_layout_name("serde-json"));
        assert!(!old_layout_name("-0123456789abcdef"));
    }
}
