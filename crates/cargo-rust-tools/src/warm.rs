//! `cargo rust warm <build-dir>`: compiles again, in the background, the
//! units a build there restored, for their incremental caches (see
//! [`cargo_rust_store::warm`]). Cargo starts it after such a build.
//!
//! One runs at a time per build directory, and takes the units listed while
//! it runs too. Each unit is compiled holding the lock Cargo holds while it
//! builds, with its restored outputs moved aside and put back after, so
//! builds never see what this rustc writes. A unit whose outputs changed
//! since it was restored was compiled again by a build, with its cache, and
//! is skipped. A build about to start leaves `warm.stop` (see the launcher):
//! the unit being compiled is given up, its outputs put back, and what is
//! left is warmed after that build.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use cargo_rust_store::warm::{WarmUnit, listed};

use crate::Result;

/// Set by Cargo for rustc to share its job slots; this rustc runs alone.
const JOBSERVER_ENV: &[&str] = &["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];

/// Appended to the name of a restored output while it is moved aside.
const ASIDE: &str = ".cargo-rust-warm";

/// What happened to one unit.
enum Done {
    Warmed,
    Skipped,
    /// A build is starting: the unit is to be warmed later.
    Stopped,
}

pub fn warm(build: &Path) -> Result<()> {
    let dir = build.join("cargo-rust");
    let queue = dir.join("warm");
    let stop = dir.join("warm.stop");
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
    // 上一次叫停留下的标记：叫停它的构建已经结束，才会启动这一次
    let _ = fs::remove_file(&stop);
    crate::gc::lower_priority();
    let journal = dir.join("warm-journal");
    recover(&journal);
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
                let _ = fs::remove_file(&stop);
                return Ok(());
            }
            let _ = fs::remove_file(&taken);
        }
    }
    Ok(())
}

fn warm_unit(unit: &WarmUnit, journal: &Path, stop: &Path) -> Done {
    let Some(out_dir) = unit.out_dir() else {
        return Done::Skipped;
    };
    let Ok(build_lock) = fs::OpenOptions::new().write(true).open(&unit.lock) else {
        return Done::Skipped;
    };
    // 等正在进行的构建结束
    while build_lock.try_lock().is_err() {
        if stop.exists() {
            return Done::Stopped;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // 拿到锁之后再核一次：构建刚重编过它，就已经有缓存了
    if !unit.unchanged() || stop.exists() {
        return if stop.exists() {
            Done::Stopped
        } else {
            Done::Skipped
        };
    }
    let Some(originals) = files_in(&out_dir) else {
        return Done::Skipped;
    };
    if write_journal(journal, &unit.lock, &out_dir, &originals).is_err() {
        return Done::Skipped;
    }
    let mut aside = Vec::new();
    for name in &originals {
        if fs::rename(out_dir.join(name), out_dir.join(aside_name(name))).is_err() {
            put_back(&out_dir, &originals, &aside);
            let _ = fs::remove_file(journal);
            return Done::Skipped;
        }
        aside.push(name.clone());
    }
    let stopped = run(unit, stop);
    put_back(&out_dir, &originals, &aside);
    let _ = fs::remove_file(journal);
    if stopped { Done::Stopped } else { Done::Warmed }
}

/// Runs rustc; `true` when it was stopped for a build.
fn run(unit: &WarmUnit, stop: &Path) -> bool {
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
    let Ok(mut child) = rustc
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return false,
            Ok(None) => {}
        }
        if stop.exists() {
            let _ = child.kill();
            let _ = child.wait();
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The regular files in `dir`, none of them moved aside.
fn files_in(dir: &Path) -> Option<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(ASIDE) {
            // 上次中断留下的：先恢复了再说
            return None;
        }
        names.push(name);
    }
    Some(names)
}

fn aside_name(name: &OsString) -> OsString {
    let mut aside = name.clone();
    aside.push(ASIDE);
    aside
}

/// Removes what rustc wrote in `out_dir` and moves back the outputs moved
/// aside, over what rustc wrote in their place.
fn put_back(out_dir: &Path, originals: &[OsString], aside: &[OsString]) {
    if let Ok(entries) = fs::read_dir(out_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let is_file = entry.file_type().is_ok_and(|t| t.is_file());
            if is_file && !originals.contains(&name) && !name.to_string_lossy().ends_with(ASIDE) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    for name in aside {
        let _ = fs::rename(out_dir.join(aside_name(name)), out_dir.join(name));
    }
}

/// Records the outputs being moved aside, so they are put back if this
/// process ends before it does: the lock, the output directory, then the
/// file names, one per line.
fn write_journal(
    journal: &Path,
    lock: &str,
    out_dir: &Path,
    names: &[OsString],
) -> std::io::Result<()> {
    let mut text = format!("{lock}\n{}\n", out_dir.display());
    for name in names {
        text.push_str(&name.to_string_lossy());
        text.push('\n');
    }
    fs::write(journal, text)
}

/// Puts back the outputs a warm that ended unexpectedly left aside. An
/// output written meanwhile, by rustc or by a build, is kept: it is never
/// replaced by an older one.
fn recover(journal: &Path) {
    let Ok(text) = fs::read_to_string(journal) else {
        return;
    };
    let mut lines = text.lines();
    let (Some(lock), Some(out_dir)) = (lines.next(), lines.next()) else {
        let _ = fs::remove_file(journal);
        return;
    };
    let Ok(build_lock) = fs::OpenOptions::new().write(true).open(lock) else {
        return;
    };
    if build_lock.lock().is_err() {
        return;
    }
    let out_dir = PathBuf::from(out_dir);
    for name in lines {
        let name = OsString::from(name);
        let path = out_dir.join(&name);
        let moved = out_dir.join(aside_name(&name));
        if !moved.exists() {
            continue;
        }
        let _ = if path.exists() {
            fs::remove_file(&moved)
        } else {
            fs::rename(&moved, &path)
        };
    }
    let _ = fs::remove_file(journal);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn outputs_are_put_back_over_what_rustc_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        fs::write(out.join("liba.rlib"), b"restored").unwrap();
        fs::write(out.join("liba.rmeta"), b"restored").unwrap();
        let originals = files_in(out).unwrap();
        let mut aside = Vec::new();
        for name in &originals {
            fs::rename(out.join(name), out.join(aside_name(name))).unwrap();
            aside.push(name.clone());
        }
        // rustc 写了新的产物和 dep-info
        fs::write(out.join("liba.rlib"), b"warm").unwrap();
        fs::write(out.join("a.d"), b"warm").unwrap();
        put_back(out, &originals, &aside);
        assert_eq!(names(out), ["liba.rlib", "liba.rmeta"]);
        assert_eq!(fs::read(out.join("liba.rlib")).unwrap(), b"restored");
        assert_eq!(fs::read(out.join("liba.rmeta")).unwrap(), b"restored");
    }

    #[test]
    fn recovery_never_replaces_newer_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        fs::create_dir(&out).unwrap();
        let lock = dir.path().join(".cargo-build-lock");
        fs::write(&lock, b"").unwrap();
        // 中断时：rlib 已经挪开、构建又写了新的；rmeta 挪开后没人写
        fs::write(out.join(format!("liba.rlib{ASIDE}")), b"restored").unwrap();
        fs::write(out.join("liba.rlib"), b"built").unwrap();
        fs::write(out.join(format!("liba.rmeta{ASIDE}")), b"restored").unwrap();
        let journal = dir.path().join("warm-journal");
        let moved = [OsString::from("liba.rlib"), OsString::from("liba.rmeta")];
        write_journal(&journal, lock.to_str().unwrap(), &out, &moved).unwrap();
        recover(&journal);
        assert_eq!(names(&out), ["liba.rlib", "liba.rmeta"]);
        assert_eq!(fs::read(out.join("liba.rlib")).unwrap(), b"built");
        assert_eq!(fs::read(out.join("liba.rmeta")).unwrap(), b"restored");
        assert!(!journal.exists());
    }

    #[test]
    fn a_directory_left_aside_is_not_warmed_again() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("liba.rlib"), b"").unwrap();
        fs::write(dir.path().join(format!("liba.rmeta{ASIDE}")), b"").unwrap();
        assert!(files_in(dir.path()).is_none());
    }
}
