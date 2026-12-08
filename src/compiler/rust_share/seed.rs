//! Shared incremental caches (`crateshare.share-incremental`, off by default).
//!
//! rustc keeps an incremental cache only when its command line is the one
//! that made it, and `--remap-path-prefix` names the checkout. With the
//! unstable `-Zremap-cwd-prefix=.` instead (rustc's working directory being
//! the workspace root) and `--out-dir` relative to it, the command line of a
//! unit of the workspace is the same in every checkout, so checkouts share one
//! incremental directory under `<store>/v3/shared-incremental/` directly.
//!
//! The workspace may lie below the checkout root, when path packages are
//! beside it (`../engine`). Paths there are not made relative by
//! `-Zremap-cwd-prefix`: an output of such a unit naming one is bound to
//! the checkout, see [`Seed::outside`].
//!
//! The unstable options need `RUSTC_BOOTSTRAP`, given for the crate being
//! compiled only, with `-Zallow-features=` so that a crate cannot use a
//! feature gate it could not use on stable. Whether rustc keeps a cache
//! made elsewhere is tried once per rustc, on a small crate (Rust 1.95 does
//! not); when it does not, the stable options are used.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use cargo_util::ProcessBuilder;
use crateshare_store::Store;
use crateshare_store::incremental::{
    ensure_shared_dir, safe_remove_tree, try_lock_shared_bucket_exclusive, unknown_unit,
    verify_shared_bucket,
};
use tracing::debug;

/// What sharing incremental caches directly across checkouts needs in a build.
pub(super) struct Seed {
    /// The workspace root, rustc's working directory for its units.
    ws_root: PathBuf,
    /// The build directory here.
    build: PathBuf,
    /// Root of the store (`<store>/v<FORMAT>`), holding `shared-incremental/`.
    store_root: PathBuf,
    /// Identifies the rustc binary and version.
    rustc_key: String,
    /// Where in the store, relative to its root, shared incremental caches
    /// for this rustc live.
    starts: String,
    /// The rustc Cargo runs: through a wrapper, which may add options, the
    /// stable ones are used.
    rustc: PathBuf,
    /// Whether rustc is a nightly, where unstable options need no
    /// `RUSTC_BOOTSTRAP` and crates may use feature gates.
    nightly: bool,
    /// Whether the user set `RUSTC_BOOTSTRAP` in the environment.
    user_bootstrap: bool,
    /// The spellings of the directories of the checkout outside the
    /// workspace holding path packages.
    outside: Vec<String>,
    /// The units compiled incrementally in this build, by `<crate>\t<-C
    /// metadata>`, and whether they used the shared incremental cache.
    units: std::sync::Mutex<std::collections::BTreeMap<String, bool>>,
}

impl Seed {
    /// `None` unless the workspace is in the checkout, the build directory
    /// is in the workspace, and `rustc` keeps a cache made in another
    /// directory. `outside` are the directories of the checkout outside the
    /// workspace holding path packages.
    #[expect(clippy::too_many_arguments, reason = "build session context")]
    pub(super) fn new(
        store: &Store,
        ws_root: &Path,
        checkout: &Path,
        outside: &[PathBuf],
        build: &Path,
        rustc: &Path,
        version: &str,
        nightly: bool,
        user_bootstrap: bool,
    ) -> Option<Seed> {
        // 租约要拿到 rustc 退出为止，Cargo 被强杀也一样；做不到时回退到私有缓存
        if !super::lease_follows_rustc() {
            return None;
        }
        if !ws_root.starts_with(checkout) || !build.starts_with(ws_root) {
            return None;
        }
        let key = rustc_key(rustc, version);
        if !keeps_caches_made_elsewhere(store.root(), rustc, &key) {
            return None;
        }
        Some(Seed {
            ws_root: ws_root.to_path_buf(),
            build: build.to_path_buf(),
            store_root: store.root().to_path_buf(),
            starts: format!("{}/{key}", crateshare_store::incremental::SHARED),
            rustc_key: key,
            rustc: rustc.to_path_buf(),
            nightly,
            user_bootstrap,
            outside: super::script::spelled(
                &outside.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
            ),
            units: Default::default(),
        })
    }

    /// What an output of a unit using a shared incremental cache may not
    /// hold to be restored elsewhere: the directories of the checkout outside
    /// the workspace, which `-Zremap-cwd-prefix` leaves as they are.
    pub(super) fn outside(&self) -> &[String] {
        &self.outside
    }

    /// The local incremental directory, shared incremental directory in the
    /// store, and crate name of `rustc`, when it compiles a unit of the
    /// workspace incrementally without a wrapper, user `-Z` options,
    /// argument files (`@path`), user `RUSTC_BOOTSTRAP`, or `RUSTC_LOG`.
    pub(super) fn applies(
        &self,
        rustc: &ProcessBuilder,
        own_no_embed_metadata: bool,
    ) -> Option<(PathBuf, PathBuf, String)> {
        // 经 wrapper 的（它可以改参数）、参数读不全的：说不清是哪个单元，记下它没走共享增量，
        // 两周内哪个 crate 的本地缓存都不早收
        let unknown = || {
            let mut units = self.units.lock().unwrap();
            units.insert(unknown_unit(crateshare_store::incremental::now()), false);
            None
        };
        if rustc.get_program() != self.rustc.as_os_str() {
            return unknown();
        }
        let (dir, crate_name, metadata) = match self.incremental_unit(rustc) {
            Ok(unit) => unit?,
            Err(()) => return unknown(),
        };
        let line = started_line(&self.build, &dir, &crate_name);
        let bootstrap_ok = !self.user_bootstrap
            && match rustc.get_env("RUSTC_BOOTSTRAP") {
                None => true,
                // 仅当本单元确实由 crateshare 开启了 no-embed-metadata 时，才允许
                // 已存在的单 crate RUSTC_BOOTSTRAP
                Some(v) => own_no_embed_metadata && v == crate_name.as_str(),
            };
        let args_ok = has_only_own_unstable_args(rustc, own_no_embed_metadata, false);
        // 带 RUSTC_LOG 写的缓存，下一次不带它编时 rustc 会在结尾崩一次：不写进各副本共用的那份
        let logs = rustc.get_env(super::RUSTC_LOG).is_some();
        let qualifies =
            rustc.get_cwd() == Some(self.ws_root.as_path()) && bootstrap_ok && args_ok && !logs;
        if let Some(line) = line {
            let mut units = self.units.lock().unwrap();
            let yes = units.entry(format!("{line}\t{metadata}")).or_insert(true);
            *yes &= qualifies;
        }
        if !qualifies {
            return None;
        }
        let rel = dir.strip_prefix(&self.build).ok()?;
        // 逐级检查非软链与库内边界；若路径异常或被软链劫持，直接回退本地增量缓存
        let shared = ensure_shared_dir(&self.store_root, &self.rustc_key, rel)?;
        Some((dir, shared, crate_name))
    }

    /// The incremental directory, in this build directory, the crate name
    /// and the `-C metadata` of `rustc`.
    fn incremental_unit(
        &self,
        rustc: &ProcessBuilder,
    ) -> Result<Option<(PathBuf, String, String)>, ()> {
        let args = expanded_args(rustc).ok_or(())?;
        let mut dir = None;
        let mut name = None;
        let mut metadata = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let next = args.get(i + 1).map(String::as_str);
            let codegen = match a.as_str() {
                "-C" | "--codegen" => next,
                a => a
                    .strip_prefix("--codegen=")
                    .or_else(|| a.strip_prefix("-C")),
            };
            if let Some(d) = codegen.and_then(|c| c.strip_prefix("incremental=")) {
                dir = Some(PathBuf::from(d));
            }
            // rustc 把每个 -C metadata 按空白拆开、全部算进去：照样拆开，用空格连起来，
            // 不同的列表连出来也不同
            if let Some(m) = codegen.and_then(|c| c.strip_prefix("metadata=")) {
                metadata.extend(m.split_whitespace().map(str::to_owned));
            }
            if a == "--crate-name" {
                name = next.map(str::to_owned);
            } else if let Some(n) = a.strip_prefix("--crate-name=") {
                name = Some(n.to_owned());
            }
        }
        let Some(dir) = dir.filter(|d| d.starts_with(&self.build)) else {
            return Ok(None);
        };
        Ok(name.map(|name| (dir, name, metadata.join(" "))))
    }

    /// Records in the build directory the crates whose caches started from
    /// other checkouts' in this build; callers hold the lock of its unit
    /// records.
    pub(super) fn save_started(&self) {
        let mut units = std::mem::take(&mut *self.units.lock().unwrap());
        // 说不清的单元按构建结束的时候记：两周从它的缓存写完时算
        let unknown = units
            .keys()
            .filter(|u| u.starts_with(crateshare_store::incremental::UNKNOWN))
            .cloned()
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            units.retain(|u, _| !unknown.contains(u));
            units.insert(unknown_unit(crateshare_store::incremental::now()), false);
        }
        if let Err(e) = crateshare_store::incremental::update_started(&self.build, &units) {
            debug!("crateshare: cannot record the caches started elsewhere: {e}");
        }
    }

    /// Makes `rustc` name paths relative to the workspace root and point
    /// `-C incremental=` directly at `shared_dir` in the store, so every
    /// checkout shares one incremental cache without cloning or duplication.
    /// Callers must have validated `shared_dir` via [`ensure_shared_dir`].
    pub(super) fn adapt(&self, rustc: &mut ProcessBuilder, crate_name: &str, shared_dir: &Path) {
        let mut inc_val = OsString::from("incremental=");
        inc_val.push(shared_dir);
        let mut args: Vec<OsString> = Vec::new();
        let old: Vec<OsString> = rustc.get_args().cloned().collect();
        let mut has_allow_features = false;
        let mut it = old.into_iter().peekable();
        while let Some(a) = it.next() {
            if let Some(s) = a.to_str() {
                if s == "-Zallow-features="
                    || (s == "-Z" && it.peek().and_then(|n| n.to_str()) == Some("allow-features="))
                {
                    has_allow_features = true;
                }
            }
            if a == "--out-dir" {
                args.push(a);
                if let Some(dir) = it.next() {
                    let rel = Path::new(&dir)
                        .strip_prefix(&self.ws_root)
                        .map_or(dir.clone(), |r| r.as_os_str().to_owned());
                    args.push(rel);
                }
                continue;
            }
            if a == "-C" || a == "--codegen" {
                if let Some(val) = it.peek() {
                    if val.to_str().is_some_and(|v| v.starts_with("incremental=")) {
                        let _ = it.next();
                        args.push(a);
                        args.push(inc_val.clone());
                        continue;
                    }
                }
                args.push(a);
                continue;
            }
            if let Some(s) = a.to_str() {
                if s.starts_with("-Cincremental=") {
                    let mut replaced = OsString::from("-C");
                    replaced.push(&inc_val);
                    args.push(replaced);
                    continue;
                }
                if s.starts_with("--codegen=incremental=") {
                    let mut replaced = OsString::from("--codegen=");
                    replaced.push(&inc_val);
                    args.push(replaced);
                    continue;
                }
            }
            args.push(a);
        }
        args.push("-Zremap-cwd-prefix=.".into());
        if !self.nightly && !has_allow_features {
            // 稳定版要靠 RUSTC_BOOTSTRAP 才收 -Z；配空名单，crate 仍然开不了任何特性门。
            // nightly 本来就收 -Z，crate 的特性门照旧可用，两样都不加
            args.push("-Zallow-features=".into());
        }
        rustc.args_replace(&args);
        if !self.nightly {
            rustc.env("RUSTC_BOOTSTRAP", crate_name);
        }
    }

    /// Where in the store, relative to its root, shared incremental caches
    /// live for this rustc.
    pub(super) fn starts(&self) -> &str {
        &self.starts
    }
}

/// Outcome of attempting to clear a crate's shared incremental directories
/// during self-heal retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClearResult {
    /// Acquired the exclusive bucket lock and removed at least one directory.
    Cleared,
    /// Another build or `warm` process holds a shared lease on this bucket;
    /// nothing in the shared directory was touched.
    Busy,
    /// Bucket was invalid or had no directories matching `crate_name`.
    Nothing,
}

/// Removes incremental cache directories of `crate_name` under `shared_dir`
/// only after verifying `shared_dir` stays inside `store_root` (no symlinks)
/// and acquiring the external exclusive bucket lock so no concurrent `rustc`
/// or `warm` process can have its active cache moved away.
pub(super) fn clear_crate_cache(
    store_root: &Path,
    shared_dir: &Path,
    crate_name: &str,
) -> ClearResult {
    static NEXT: portable_atomic::AtomicU64 = portable_atomic::AtomicU64::new(0);
    if verify_shared_bucket(store_root, shared_dir).is_none() {
        return ClearResult::Nothing;
    }
    let _bucket_lock = match try_lock_shared_bucket_exclusive(store_root, shared_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => return ClearResult::Busy,
        Err(_) => return ClearResult::Nothing,
    };
    let prefix = format!("{crate_name}-");
    let Ok(entries) = fs::read_dir(shared_dir) else {
        return ClearResult::Nothing;
    };
    let mut removed = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        // 只删真实目录，绝不跟随符号链接
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let n = NEXT.fetch_add(1, portable_atomic::Ordering::Relaxed);
        let gone = shared_dir.join(format!(".crateshare-gone-{}-{n}", std::process::id()));
        if fs::rename(&path, &gone).is_ok() {
            let _ = safe_remove_tree(&gone);
            removed = true;
        }
    }
    if removed {
        ClearResult::Cleared
    } else {
        ClearResult::Nothing
    }
}

/// Returns a copy of `rustc` whose `-C incremental=` points to `inc_dir`.
/// Used to fall back to a checkout-private incremental directory when a shared
/// incremental bucket is locked by another process or unavailable.
pub(super) fn redirect_incremental(rustc: &ProcessBuilder, inc_dir: &Path) -> ProcessBuilder {
    let mut cloned = rustc.clone();
    let mut inc_val = OsString::from("incremental=");
    inc_val.push(inc_dir);
    let mut args: Vec<OsString> = Vec::new();
    let old: Vec<OsString> = rustc.get_args().cloned().collect();
    let mut it = old.into_iter().peekable();
    while let Some(a) = it.next() {
        if a == "-C" || a == "--codegen" {
            if let Some(val) = it.peek() {
                if val.to_str().is_some_and(|v| v.starts_with("incremental=")) {
                    let _ = it.next();
                    args.push(a);
                    args.push(inc_val.clone());
                    continue;
                }
            }
            args.push(a);
            continue;
        }
        if let Some(s) = a.to_str() {
            if s.starts_with("-Cincremental=") {
                let mut replaced = OsString::from("-C");
                replaced.push(&inc_val);
                args.push(replaced);
                continue;
            }
            if s.starts_with("--codegen=incremental=") {
                let mut replaced = OsString::from("--codegen=");
                replaced.push(&inc_val);
                args.push(replaced);
                continue;
            }
        }
        args.push(a);
    }
    cloned.args_replace(&args);
    cloned
}

/// Whether any argument in `args` specifies an unstable `-Z` option or an
/// `@argfile` that could hide unstable options.
pub(super) fn has_any_unstable_or_argfile<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter()
        .map(AsRef::as_ref)
        .any(|a| a.starts_with('@') || unstable_option(a))
}

/// Whether `rustc` has no `@argfile` and no `-Z` options other than the exact
/// ones crateshare itself injected on this unit (`own_no_embed_metadata`
/// allows one `embed-metadata=no` plus at most one `allow-features=`;
/// `own_shared_inc` allows one `remap-cwd-prefix=.` plus at most one
/// `allow-features=`). User-supplied `-Zembed-metadata=no` when
/// `own_no_embed_metadata` is false is rejected so crateshare never injects
/// `RUSTC_BOOTSTRAP` to unlock user unstable flags.
pub(super) fn has_only_own_unstable_args(
    rustc: &ProcessBuilder,
    own_no_embed_metadata: bool,
    own_shared_inc: bool,
) -> bool {
    let args: Vec<&str> = match rustc.get_args().map(|a| a.to_str()).collect() {
        Some(v) => v,
        None => return false,
    };
    let mut allowed_embed = usize::from(own_no_embed_metadata);
    let mut allowed_remap = usize::from(own_shared_inc);
    let mut allowed_empty_features = usize::from(own_no_embed_metadata || own_shared_inc);
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a.starts_with('@') {
            return false;
        }
        let (val, step) = if a == "-Z" || a == "--Z" {
            let Some(val) = args.get(i + 1).copied() else {
                return false;
            };
            (Some(val), 2)
        } else if let Some(val) = a.strip_prefix("-Z").or_else(|| a.strip_prefix("--Z=")) {
            (Some(val), 1)
        } else {
            if unstable_option(a) {
                return false;
            }
            (None, 1)
        };
        if let Some(val) = val {
            match val {
                "embed-metadata=no" if allowed_embed > 0 => allowed_embed -= 1,
                "remap-cwd-prefix=." if allowed_remap > 0 => allowed_remap -= 1,
                "allow-features=" if allowed_empty_features > 0 => allowed_empty_features -= 1,
                _ => return false,
            }
        }
        i += step;
    }
    true
}

/// The arguments of `rustc`, with those of the files it reads arguments
/// from (`@path`, one by line) in place: they decide the unit as much as the
/// others. None when they cannot all be read as rustc does, `@shell:path`
/// included (shell words with `-Zshell-argfiles`, a file named so without).
fn expanded_args(rustc: &ProcessBuilder) -> Option<Vec<String>> {
    let mut args = Vec::new();
    for a in rustc.get_args() {
        let a = a.to_str()?;
        let Some(file) = a.strip_prefix('@') else {
            args.push(a.to_owned());
            continue;
        };
        if file.starts_with("shell:") {
            return None;
        }
        // rustc 按自己的工作目录找相对路径
        let path = match rustc.get_cwd() {
            Some(cwd) => cwd.join(file),
            None => PathBuf::from(file),
        };
        let text = fs::read_to_string(path).ok()?;
        args.extend(text.lines().map(str::to_owned));
    }
    Some(args)
}

/// The line of [`crateshare_store::incremental::started`] for `crate_name`
/// compiled with the incremental directory `dir` of `build`.
fn started_line(build: &Path, dir: &Path, crate_name: &str) -> Option<String> {
    let rel = dir.strip_prefix(build).ok()?.to_str()?;
    Some(format!("{}/{crate_name}", rel.replace('\\', "/")))
}

/// Whether `arg` gives rustc an unstable option: `-Z`, alone or after short
/// flags it is combined with (`-gZ...`), or `--Z` (one letter after two
/// dashes is the short option). Taken from the first letter with a value on,
/// the rest is that value.
fn unstable_option(arg: &str) -> bool {
    if let Some(long) = arg.strip_prefix("--") {
        return long.split('=').next() == Some("Z");
    }
    let Some(short) = arg.strip_prefix('-') else {
        return false;
    };
    for c in short.chars() {
        match c {
            'Z' => return true,
            // rustc 不带值的短选项；其余字母后面跟的是值
            'g' | 'O' | 'h' | 'v' | 'V' => continue,
            _ => return false,
        }
    }
    false
}

const PROBE_SOURCE: &str = "pub fn probe_a(x: u32) -> u32 { x.wrapping_mul(3) }\n\
                            pub fn probe_b(x: &str) -> usize { x.len() }\n";

/// Names a rustc, by its version and path, in the store.
fn rustc_key(rustc: &Path, version: &str) -> String {
    let mut key = crateshare_store::KeyHasher::new("crateshare rustc")
        .str(version)
        .str(&rustc.to_string_lossy())
        .finish()
        .to_hex();
    key.truncate(16);
    key
}

/// Whether `rustc` keeps an incremental cache made in another directory
/// with the options of [`Seed::adapt`]: tried once, the answer kept in the
/// store for this rustc (`key`).
fn keeps_caches_made_elsewhere(store: &Path, rustc: &Path, key: &str) -> bool {
    let answer = store
        .join("probes")
        .join(format!("share-incremental-{key}"));
    if let Ok(s) = fs::read_to_string(&answer) {
        return s.trim() == "yes";
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let work = store
        .join("tmp")
        .join(format!("probe-{}-{nanos}", std::process::id()));
    let kept = probe(&work, rustc).unwrap_or_else(|e| {
        debug!("crateshare: cannot try sharing incremental caches: {e}");
        false
    });
    let _ = fs::remove_dir_all(&work);
    let tmp = answer.with_extension(format!("{}", std::process::id()));
    let written = fs::create_dir_all(store.join("probes"))
        .and_then(|()| fs::write(&tmp, if kept { "yes\n" } else { "no\n" }))
        .and_then(|()| fs::rename(&tmp, &answer));
    if let Err(e) = written {
        debug!("crateshare: cannot keep whether incremental caches are shared: {e}");
    }
    kept
}

/// Compiles a small crate in `work/a`, then in `work/b` from a clone of its
/// cache: rustc keeps it when it compiles nothing again, which
/// `-C save-temps` shows (`.no-opt.bc` files are what code generation left).
fn probe(work: &Path, rustc: &Path) -> io::Result<bool> {
    let compile = |dir: &Path| -> io::Result<usize> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("lib.rs"), PROBE_SOURCE)?;
        let status = Command::new(rustc)
            .current_dir(dir)
            .env("RUSTC_BOOTSTRAP", "crateshare_probe")
            .args(["--crate-name", "crateshare_probe", "--crate-type", "lib"])
            .args([
                "--edition",
                "2021",
                "lib.rs",
                "--emit=link",
                "-C",
                "save-temps",
            ])
            .arg("-C")
            .arg({
                let mut a = OsString::from("incremental=");
                a.push(dir.join("inc"));
                a
            })
            .args([
                "--out-dir",
                "out",
                "-Zremap-cwd-prefix=.",
                "-Zallow-features=",
            ])
            .output()?;
        if !status.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&status.stderr).into_owned(),
            ));
        }
        Ok(fs::read_dir(dir.join("out"))?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".no-opt.bc"))
            .count())
    };
    let (a, b) = (work.join("a"), work.join("b"));
    if compile(&a)? == 0 {
        return Ok(false);
    }
    copy_tree(&a.join("inc"), &b.join("inc"))?;
    Ok(compile(&b)? == 0)
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &target)?;
        } else {
            fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argument_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("flags"), "-C\nmetadata=a b\n").unwrap();
        let mut rustc = ProcessBuilder::new("rustc");
        rustc
            .cwd(dir.path())
            .arg("--crate-name")
            .arg("foo")
            .arg("@flags");
        assert_eq!(
            expanded_args(&rustc).unwrap(),
            ["--crate-name", "foo", "-C", "metadata=a b"]
        );
        // rustc 的读法照不了、读不到的：说不清
        rustc.arg("@shell:flags");
        assert!(expanded_args(&rustc).is_none());
        let mut rustc = ProcessBuilder::new("rustc");
        rustc.cwd(dir.path()).arg("@missing");
        assert!(expanded_args(&rustc).is_none());
    }

    #[test]
    fn unstable_options() {
        for yes in ["-Zfoo", "-Z", "-gZfoo", "-OgZfoo", "-vZ", "--Z", "--Z=foo"] {
            assert!(unstable_option(yes), "{yes}");
        }
        for no in [
            "--Zfoo",
            "-Cfoo=-Z",
            "-lZlib",
            "-g",
            "-O",
            "foo",
            "-",
            "--crate-name",
            "--",
        ] {
            assert!(!unstable_option(no), "{no}");
        }
    }
}
