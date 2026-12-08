//! Same-volume checks and default store discovery shared by Cargo and
//! `cargo-rust-tools`.

use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use crate::Stat;

/// Subdirectory under `$CARGO_HOME` used as the default cross-project store
/// when it resides on the same volume as the build directory.
pub const DEFAULT_STORE_PARTS: [&str; 2] = ["cargo-rust", "store"];

/// Returns the default global store path under `cargo_home`.
pub fn default_global_store(cargo_home: &Path) -> PathBuf {
    cargo_home
        .join(DEFAULT_STORE_PARTS[0])
        .join(DEFAULT_STORE_PARTS[1])
}

/// The device number of the volume holding `dir`, for the store's
/// registration of build directories; `None` where it is not known.
#[cfg(unix)]
pub fn volume_of(dir: &Path) -> Option<u64> {
    Stat::of(dir).ok().map(|s| s.dev)
}

#[cfg(not(unix))]
pub fn volume_of(_dir: &Path) -> Option<u64> {
    None
}

/// Nearest existing ancestor of `path` (or `path` itself when it exists).
/// Returns `None` if `path` or an existing component is a broken symlink.
fn existing_ancestor(path: &Path) -> Option<&Path> {
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                // 悬空符号链接不退回父目录，避免把不存在的目标误判到宿主盘
                return ancestor.exists().then_some(ancestor);
            }
            Ok(_) => return Some(ancestor),
            Err(_) => continue,
        }
    }
    None
}

/// Whether `a` and `b` reside on the same volume. Paths that do not yet exist
/// are resolved through their nearest existing ancestor so discovery never has
/// to create directories before deciding.
#[cfg(unix)]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    let Some(ea) = existing_ancestor(a) else {
        return false;
    };
    let Some(eb) = existing_ancestor(b) else {
        return false;
    };
    match (Stat::of(ea), Stat::of(eb)) {
        (Ok(sa), Ok(sb)) => sa.dev == sb.dev,
        _ => false,
    }
}

/// Whether `a` and `b` reside on the same volume: on non-Unix platforms, under
/// the same drive or share prefix; volumes mounted in folders are not told
/// apart.
#[cfg(not(unix))]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    let prefix = |p: &Path| {
        existing_ancestor(p)
            .and_then(|e| e.canonicalize().ok())
            .and_then(|p| {
                p.components()
                    .next()
                    .map(|c| c.as_os_str().to_ascii_lowercase())
            })
    };
    matches!((prefix(a), prefix(b)), (Some(x), Some(y)) if x == y)
}

/// Resolves the default store directory when `[cargo-rust] store` is not
/// explicitly configured:
///
/// 1. `$CARGO_HOME/cargo-rust/store` when it is on the same volume as
///    `reference` (enabling zero-config cross-project sharing with zero-copy
///    clones).
/// 2. Otherwise `<git_common_dir>/cargo-rust` so repositories on external
///    volumes still share across all of their worktrees without failing.
pub fn resolve_default_store(
    cargo_home: Option<&Path>,
    reference: &Path,
    git_common_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(home) = cargo_home {
        let global = default_global_store(home);
        if same_volume(&global, reference) {
            return Some(global);
        }
    }
    git_common_dir
        .map(|git| git.join("cargo-rust"))
        .filter(|store| same_volume(store, reference))
}

/// Lexically normalizes `.` and `..` components without following symlinks,
/// matching `cargo_util::paths::normalize_path`.
fn normalize_path(path: &Path) -> PathBuf {
    let mut components = path.components().peekable();
    let mut ret = if let Some(c @ Component::Prefix(..)) = components.peek().cloned() {
        components.next();
        PathBuf::from(c.as_os_str())
    } else {
        PathBuf::new()
    };
    for component in components {
        match component {
            Component::Prefix(..) => unreachable!(),
            Component::RootDir => ret.push(Component::RootDir),
            Component::CurDir => {}
            Component::ParentDir => {
                if ret.ends_with(Component::ParentDir) {
                    ret.push(Component::ParentDir);
                } else {
                    let popped = ret.pop();
                    if !popped && !ret.has_root() {
                        ret.push(Component::ParentDir);
                    }
                }
            }
            Component::Normal(c) => ret.push(c),
        }
    }
    ret
}

/// Returns `(common_git_dir, own_git_dir)` for the repository/worktree holding
/// `dir`, shared verbatim between Cargo builds and `cargo-rust-tools`.
pub fn git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    for ancestor in dir.ancestors() {
        let dot_git = ancestor.join(".git");
        let Ok(meta) = std::fs::metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some((dot_git.clone(), dot_git));
        }
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let own = normalize_path(&ancestor.join(text.strip_prefix("gitdir:")?.trim()));
        // 仅 linked worktree 会写 commondir 指向主仓库 .git；独立子模块（.git 指向
        // ../.git/modules/<name> 且无 commondir）和 --separate-git-dir 的公共目录就是 gitdir 本身
        let common = std::fs::read_to_string(own.join("commondir"))
            .map(|c| normalize_path(&own.join(c.trim())))
            .unwrap_or_else(|_| own.clone());
        return Some((common, own));
    }
    None
}

/// Returns the common git directory for `dir` (workspace root), used as the
/// external-volume store fallback `<git_common_dir>/cargo-rust`.
pub fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    let (common, _) = git_dirs(dir)?;
    Some(common)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_global_store_on_same_volume() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("cargo-home");
        let build = tmp.path().join("project").join("target");
        // 尚不存在的子目录也能通过最近祖先判定同卷，无需提前建目录
        let resolved = resolve_default_store(
            Some(&home),
            &build,
            Some(tmp.path().join("repo").join(".git")),
        );
        assert_eq!(resolved, Some(home.join("cargo-rust").join("store")));
        assert!(!home.exists());
    }

    #[test]
    fn falls_back_to_git_common_dir_without_cargo_home() {
        let tmp = tempfile::tempdir().unwrap();
        let git = tmp.path().join("repo").join(".git");
        let resolved = resolve_default_store(None, tmp.path(), Some(git.clone()));
        assert_eq!(resolved, Some(git.join("cargo-rust")));
    }

    #[test]
    fn git_common_dir_resolves_repo_and_worktree_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt1");
        let wt_git = repo.join(".git/worktrees/wt1");
        std::fs::create_dir_all(&wt_git).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();

        assert_eq!(git_common_dir(&repo), Some(repo.join(".git")));
        assert_eq!(git_common_dir(&wt), Some(repo.join(".git")));

        // 无 commondir 的独立 Git 子模块：公共目录必须是 modules/sub 本身，绝不退回外层 repo/.git
        let sub = repo.join("sub");
        let sub_git = repo.join(".git/modules/sub");
        std::fs::create_dir_all(&sub_git).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
        assert_eq!(git_common_dir(&sub), Some(sub_git));
    }

    #[cfg(unix)]
    #[test]
    fn git_fallback_rejects_store_on_different_volume() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("cargo-home");
        let git = tmp.path().join("repo").join(".git");
        std::fs::create_dir_all(&git).unwrap();
        // 悬空符号链接令 same_volume 返回 false，模拟 target 软链到另一卷时隐式回退绝不误选内卷库
        let cross_ref = tmp.path().join("cross-target");
        std::os::unix::fs::symlink(tmp.path().join("missing-other-vol"), &cross_ref).unwrap();
        assert_eq!(resolve_default_store(Some(&home), &cross_ref, Some(git)), None);
    }
}
