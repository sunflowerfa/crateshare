//! Sharing the runs of build scripts between checkouts: of registry and git
//! packages, unless named in `crateshare.unshared-build-scripts`, and of the
//! path packages named in `crateshare.build-scripts`.
//!
//! A build script may read anything. A registry or git package never
//! changes, and Cargo itself does not run its script again in a build
//! directory unless what it declared changed; a run restored from the store
//! is checked the same way, with more in its key. A path package's runs are
//! only shared once its script was reviewed, named alone or with the version
//! reviewed (`name@1.2.3`). A run is keyed by the script's content, the
//! package, the environment Cargo gives the script, the inherited variables
//! its C toolchain is found and configured by, and what the C compilers say
//! they are. What the run read is only known after it: the files and
//! variables it declared with `rerun-if-changed` and `rerun-if-env-changed`,
//! as Cargo parsed them, or else the files of the package and their list, as
//! Cargo checks itself. A stored run is restored when those still match, by
//! replacing `OUT_DIR` with its files and replaying what the script printed;
//! units built from the restored `OUT_DIR` are then restored too. Runs whose
//! `OUT_DIR` holds links, empty directories or executables, or whose output
//! names this checkout or a path outside `OUT_DIR`, are not stored.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use cargo_util::ProcessBuilder;
use crateshare_store::{
    Entry, Input, Key, KeyHasher, Manifest, Origin, Provenance, Snapshot, Stat, UnitLock,
    UnitRecord, changed_since, hash_bytes,
};
use filetime::FileTime;
use tracing::debug;

use super::{Session, VOLATILE_ENV, restored_key, walk_files};
use crate::compiler::BuildOutput;
use crate::compiler::{BuildRunner, Unit};
use crate::util::CargoResult;

/// Variables a C toolchain is found and configured by, which build scripts
/// do not always declare (the `cc` crate does not when told not to). Also
/// read with a `HOST_` or `TARGET_` prefix, or a target after `_` or `-`;
/// with `*_DEPLOYMENT_TARGET`, their inherited values go into every key, and
/// for `PATH` what it finds, see [`PATH_PROGRAMS`].
const TOOL_ENV: &[&str] = &[
    "CC",
    "CXX",
    "AR",
    "ARFLAGS",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "LDFLAGS",
    "RANLIB",
    "RANLIBFLAGS",
    "NM",
    "CRATE_CC_NO_DEFAULTS",
    "CROSS_COMPILE",
    "SDKROOT",
    "DEVELOPER_DIR",
    "PKG_CONFIG",
    "CMAKE",
    "CLANG_PATH",
    "LIBCLANG_PATH",
    "BINDGEN_EXTRA_CLANG_ARGS",
];

/// The programs linking and build scripts commonly run. Where `PATH` finds each
/// goes into the keys of build script runs and of the units rustc links, not
/// `PATH` itself: shells, editors and agents put directories of their own there,
/// some a new one every time they start.
#[cfg(unix)]
const PATH_PROGRAMS: &[&str] = &[
    "ar",
    "as",
    "autoconf",
    "automake",
    "autoreconf",
    "awk",
    "bash",
    "brew",
    "c++",
    "cargo",
    "cc",
    "clang",
    "clang++",
    "cmake",
    "cpp",
    "flex",
    "g++",
    "gcc",
    "git",
    "gmake",
    "install_name_tool",
    "ld",
    "ld.lld",
    "ld64.lld",
    "libtool",
    "lipo",
    "llvm-config",
    "m4",
    "make",
    "meson",
    "nasm",
    "ninja",
    "nm",
    "node",
    "objcopy",
    "patch",
    "perl",
    "pkg-config",
    "pkgconf",
    "protoc",
    "python",
    "python3",
    "ranlib",
    "rustc",
    "sed",
    "sh",
    "strip",
    "swiftc",
    "tar",
    "xcodebuild",
    "xcrun",
    "yasm",
    // 链接：没写 `linker` 时 rustc 按目标平台用的几个，和它们会带起来的
    "arm-none-eabi-gcc",
    "arm-none-eabi-ld",
    "avr-gcc",
    "dlltool",
    "dsymutil",
    "emcc",
    "i686-w64-mingw32-ar",
    "i686-w64-mingw32-dlltool",
    "i686-w64-mingw32-gcc",
    "lld",
    "mold",
    "rust-lld",
    "wasm-ld",
    "x86_64-w64-mingw32-ar",
    "x86_64-w64-mingw32-dlltool",
    "x86_64-w64-mingw32-gcc",
];

/// Where `path` finds each of [`PATH_PROGRAMS`].
#[cfg(unix)]
pub(super) fn path_programs(path: &str) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(path) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    let mut out = String::new();
    for program in PATH_PROGRAMS {
        if let Some(found) = first_in(dirs.iter().cloned(), program) {
            out.push_str(&format!("{program}: {}\n", found.display()));
        }
    }
    out
}

/// The program `path` finds for `name`.
#[cfg(unix)]
pub(super) fn find_program(name: &str, path: &str) -> Option<PathBuf> {
    first_in(std::env::split_paths(path), name)
}

#[cfg(unix)]
fn first_in(mut dirs: impl Iterator<Item = PathBuf>, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    dirs.find_map(|dir| {
        let program = dir.join(name);
        fs::metadata(&program)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .then_some(program)
    })
}

#[cfg(not(unix))]
pub(super) fn find_program(_name: &str, _path: &str) -> Option<PathBuf> {
    None
}

#[cfg(not(unix))]
pub(super) fn path_programs(path: &str) -> String {
    path.to_owned()
}

/// Whether `name` is one of [`TOOL_ENV`].
fn is_tool_env(name: &str) -> bool {
    if name == "PATH" || name.ends_with("_DEPLOYMENT_TARGET") {
        return true;
    }
    let base = name
        .strip_prefix("HOST_")
        .or_else(|| name.strip_prefix("TARGET_"))
        .unwrap_or(name);
    TOOL_ENV.iter().any(|t| {
        base.strip_prefix(t)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['_', '-']))
    })
}

/// The inherited variables of [`TOOL_ENV`], sorted.
pub(super) fn tool_env<'a>(env: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(String, String)> {
    let mut out: Vec<_> = env
        .filter(|(name, _)| is_tool_env(name))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    out.sort();
    out
}

/// What the C and C++ compilers the `cc` crate picks for the target of
/// `cmd` say they are (`--version`; for MSVC, see [`msvc`]), and for macOS
/// the SDK's version and build: compilers and SDKs updated in place keep
/// their paths. A compiler that is not installed is noted as such: a script
/// that needs it fails, and once it is installed the key changes. `None`
/// when a compiler cannot be told or does not answer, as for the default
/// compilers of cross targets other than Windows GNU: then the run is not
/// shared.
fn toolchain(session: &Session, cmd: &ProcessBuilder) -> Option<String> {
    let get = |name: &str| cmd.get_env(name).and_then(|v| v.into_string().ok());
    let target = get("TARGET").unwrap_or_default();
    let path = get("PATH").unwrap_or_default();
    let cwd = cmd.get_cwd().map(Path::to_path_buf);
    let programs = compilers(cmd)?;
    let sdk = get("SDKROOT").unwrap_or_else(|| "macosx".to_owned());
    let developer = get("DEVELOPER_DIR").unwrap_or_default();
    // 相对路径的编译器要按脚本的工作目录找，工作目录也算进缓存键
    let relative = programs
        .iter()
        .any(|(_, c)| matches!(c, Compiler::Program(p) if p.contains(['/', '\\']) && !Path::new(p).is_absolute()));
    let cache_key = format!(
        "{target}\0{programs:?}\0{path}\0{sdk}\0{developer}\0{}",
        if relative {
            cwd.as_deref()
                .map(Path::to_string_lossy)
                .unwrap_or_default()
        } else {
            Default::default()
        }
    );
    if let Some(known) = session.toolchains.lock().unwrap().get(&cache_key) {
        return known.clone();
    }
    // 探测用脚本自己的环境和工作目录：Cargo 给脚本单独设的变量（如 DEVELOPER_DIR）也带上
    // `missing`：程序不在时记下的内容；不给就当作认不出
    let probe = |program: &str, args: &[&str], missing: Option<&str>| -> Option<String> {
        let mut c = std::process::Command::new(program);
        c.args(args);
        for (name, value) in cmd.get_envs() {
            match value {
                Some(v) => c.env(name, v),
                None => c.env_remove(name),
            };
        }
        if let Some(cwd) = &cwd {
            c.current_dir(cwd);
        }
        let o = match c.output() {
            Ok(o) => o,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return missing.map(str::to_owned),
            Err(_) => return None,
        };
        if !o.status.success() {
            return None;
        }
        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&o.stderr));
        Some(text)
    };
    let found = (|| {
        let mut out = String::new();
        for (var, compiler) in &programs {
            match compiler {
                Compiler::Program(program) => {
                    let (exe, mut args) = words_of(program)?;
                    args.push("--version");
                    let said = probe(exe, &args, Some("not installed\n"))?;
                    out.push_str(&format!("{var}: {program}\n{said}"));
                }
                Compiler::Msvc => {
                    let found = msvc(cmd, &target).map(|s| session.roots.normalize(&s))?;
                    out.push_str(&format!("{var}: cl.exe\n{found}"));
                }
            }
        }
        if target.ends_with("-apple-darwin") {
            for what in ["--show-sdk-version", "--show-sdk-build-version"] {
                out.push_str(&probe("xcrun", &["--sdk", &sdk, what], None)?);
            }
        }
        Some(out)
    })();
    session
        .toolchains
        .lock()
        .unwrap()
        .insert(cache_key, found.clone());
    found
}

/// Runs a build script as Cargo does, streaming its output. When it fails
/// with the flags [`ScriptShare::start`] added for C compilers, runs it
/// again without them.
pub fn exec_script(
    shared: &mut Option<ScriptStarted>,
    cmd: &mut ProcessBuilder,
    on_stdout_line: &mut dyn FnMut(&str) -> CargoResult<()>,
    on_stderr_line: &mut dyn FnMut(&str) -> CargoResult<()>,
) -> CargoResult<Output> {
    let Some(started) = shared.as_mut().filter(|s| !s.added.is_empty()) else {
        return cmd.exec_with_streaming(on_stdout_line, on_stderr_line, true);
    };
    // 带着映射的这次先把输出攒着：失败了就当没跑过，它打印的错误不交给 Cargo
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let first = cmd.exec_with_streaming(
        &mut |line| {
            out.push(line.to_owned());
            Ok(())
        },
        &mut |line| {
            err.push(line.to_owned());
            Ok(())
        },
        true,
    );
    let failure = match first {
        Ok(output) => {
            replay(&out, &err, on_stdout_line, on_stderr_line)?;
            return Ok(output);
        }
        Err(e) => e,
    };
    started.without_prefix_map(cmd);
    // 第一次写了一半的东西不留给第二次；清不干净就不重跑，照第一次的失败报告
    let cleared = cmd.get_env("OUT_DIR").map_or(Ok(()), |out_dir| {
        let out_dir = PathBuf::from(out_dir);
        fs::remove_dir_all(&out_dir).and_then(|()| fs::create_dir_all(&out_dir))
    });
    if let Err(e) = cleared {
        debug!("crateshare: cannot empty OUT_DIR to run the build script again: {e}");
        replay(&out, &err, on_stdout_line, on_stderr_line)?;
        return Err(failure);
    }
    cmd.exec_with_streaming(on_stdout_line, on_stderr_line, true)
}

/// Gives the lines a run printed to the callbacks they were kept from.
fn replay(
    out: &[String],
    err: &[String],
    on_stdout_line: &mut dyn FnMut(&str) -> CargoResult<()>,
    on_stderr_line: &mut dyn FnMut(&str) -> CargoResult<()>,
) -> CargoResult<()> {
    for line in out {
        on_stdout_line(line)?;
    }
    for line in err {
        on_stderr_line(line)?;
    }
    Ok(())
}

/// The path an instruction a build script printed names, if it names one:
/// the directory of `rustc-link-search`, or the value of other instructions
/// and metadata (`cargo:include=...`), which other build scripts may read.
fn printed_path(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("cargo::")
        .or_else(|| line.strip_prefix("cargo:"))?;
    let (key, value) = rest.split_once('=')?;
    let value = match key {
        "rustc-link-search" => value.split_once('=').map_or(value, |(_, dir)| dir),
        "rustc-link-arg"
        | "rustc-link-arg-bins"
        | "rustc-link-arg-tests"
        | "rustc-link-lib"
        | "rustc-cfg"
        | "rustc-check-cfg"
        | "rustc-env"
        | "rustc-flags"
        | "warning"
        | "error"
        | "rerun-if-changed"
        | "rerun-if-env-changed" => return None,
        "metadata" => value.split_once('=')?.1,
        _ => value,
    };
    // 只看整个值是一个绝对路径的：Unix 路径、盘符路径（两种分隔符）、UNC 路径
    let drive = value.as_bytes().get(1) == Some(&b':')
        && matches!(value.as_bytes().get(2), Some(b'\\' | b'/'));
    (value.starts_with('/') || value.starts_with("\\\\") || drive).then_some(value)
}

/// A C or C++ compiler the `cc` crate would use.
#[derive(Debug)]
enum Compiler {
    /// A program, as named or by default.
    Program(String),
    /// The `cl.exe` of MSVC, found as `cc` finds it when none is named.
    Msvc,
}

/// What tells apart the `cl.exe` the `cc` crate finds for `target` when no
/// compiler is named: its path, which names the version of the tools, its
/// size and time, and the variables it is run with (the `INCLUDE` and `LIB`
/// naming the Windows SDK), but `PATH`; `None` if it is not found.
#[cfg(windows)]
fn msvc(cmd: &ProcessBuilder, target: &str) -> Option<String> {
    /// The variables the build script, and so `cc`, sees.
    struct ScriptEnv<'a>(&'a ProcessBuilder);
    impl find_msvc_tools::EnvGetter for ScriptEnv<'_> {
        fn get_env(&self, name: &'static str) -> Option<find_msvc_tools::Env> {
            self.0.get_env(name).map(find_msvc_tools::Env::Owned)
        }
    }
    let arch = target.split('-').next()?;
    let tool = find_msvc_tools::find_tool_with_env(arch, "cl.exe", &ScriptEnv(cmd))?;
    let meta = fs::metadata(tool.path()).ok()?;
    let mut out = format!(
        "{} {} {:?}\n",
        tool.path().display(),
        meta.len(),
        meta.modified().ok()?
    );
    for (name, value) in tool.env() {
        if !name.eq_ignore_ascii_case("PATH") {
            let (name, value) = (name.to_string_lossy(), value.to_string_lossy());
            out.push_str(&format!("{name}={value}\n"));
        }
    }
    Some(out)
}

#[cfg(not(windows))]
fn msvc(_cmd: &ProcessBuilder, _target: &str) -> Option<String> {
    None
}

/// The C and C++ compilers (`CC`, `CXX`) the `cc` crate picks for the
/// target of `cmd`; `None` when that cannot be told.
fn compilers(cmd: &ProcessBuilder) -> Option<Vec<(&'static str, Compiler)>> {
    let get = |name: &str| cmd.get_env(name).and_then(|v| v.into_string().ok());
    let target = get("TARGET").unwrap_or_default();
    let host = get("HOST").unwrap_or_default();
    let under = target.replace('-', "_");
    let kind = if target == host { "HOST" } else { "TARGET" };
    let mut programs = Vec::new();
    for (var, default, gnu, clang) in [
        ("CC", "cc", "gcc", "clang"),
        ("CXX", "c++", "g++", "clang++"),
    ] {
        let set = [
            format!("{var}_{target}"),
            format!("{var}_{under}"),
            format!("{kind}_{var}"),
            var.to_owned(),
        ]
        .iter()
        .find_map(|n| get(n));
        // 交叉编译时 cc 还会按 CROSS_COMPILE、RUSTC_LINKER 推前缀：认不准就不共享
        let prefixed = get("CROSS_COMPILE").is_some() || get("RUSTC_LINKER").is_some();
        let compiler = match set {
            Some(v) => Compiler::Program(v),
            // 在 Windows 上为 Windows 构建时 cc 不看前缀：MSVC 自己去找 cl.exe，gnullvm 用 clang，GNU 用 gcc
            None if cfg!(windows) && target.contains("-windows") => {
                if target.ends_with("-msvc") {
                    Compiler::Msvc
                } else if target.ends_with("-gnullvm") {
                    Compiler::Program(format!("{clang}.exe"))
                } else {
                    Compiler::Program(format!("{gnu}.exe"))
                }
            }
            None if target == host && !target.contains("-msvc") => {
                Compiler::Program(default.to_owned())
            }
            None if target.ends_with("-windows-gnu") && !prefixed => {
                let arch = target.split('-').next().unwrap_or_default();
                Compiler::Program(format!("{arch}-w64-mingw32-{gnu}"))
            }
            None => return None,
        };
        programs.push((var, compiler));
    }
    Some(programs)
}

/// A compiler setting split as `cc` does: the whole value when it is an
/// existing file (its path may hold spaces), else its words.
fn words_of(program: &str) -> Option<(&str, Vec<&str>)> {
    if Path::new(program).is_file() {
        return Some((program, Vec::new()));
    }
    let mut words = program.split_whitespace();
    Some((words.next()?, words.collect()))
}

/// Whether the compiler `program` takes `-ffile-prefix-map`, found by
/// compiling an empty file with it, as `cmd` would run it.
fn takes_prefix_map(session: &Session, cmd: &ProcessBuilder, program: &str, cxx: bool) -> bool {
    let path = cmd.get_env("PATH").unwrap_or_default();
    let cache_key = format!("prefix-map\0{program}\0{cxx}\0{}", path.to_string_lossy());
    // 探测时一直拿着锁：同一个编译器只探一次，几个构建脚本也不会同时写探测文件
    let mut known = session.toolchains.lock().unwrap();
    if let Some(found) = known.get(&cache_key) {
        return found.is_some();
    }
    let ok = (|| {
        let (exe, args) = words_of(program)?;
        let dir = session.report_path.parent()?.join("probe");
        fs::create_dir_all(&dir).ok()?;
        let src = dir.join(if cxx { "probe.cpp" } else { "probe.c" });
        fs::write(&src, "int crateshare_probe;\n").ok()?;
        let mut c = std::process::Command::new(exe);
        c.args(args)
            .arg("-ffile-prefix-map=/crateshare-probe=.")
            .arg("-c")
            .arg(&src)
            .arg("-o")
            .arg(dir.join("probe.o"));
        for (name, value) in cmd.get_envs() {
            match value {
                Some(v) => c.env(name, v),
                None => c.env_remove(name),
            };
        }
        let out = c.output().ok()?;
        out.status.success().then_some(())
    })()
    .is_some();
    known.insert(cache_key, ok.then(String::new));
    ok
}

/// The state of an input that is a directory: the names and contents of
/// the files below it, and its empty directories.
const DIR_PREFIX: &str = "dir:";
/// The state of the files of a package Cargo checks whole: their names.
const PACKAGE_PREFIX: &str = "package:";
/// The state of an input that does not exist.
const ABSENT: &str = "absent";

/// A build script run that may be restored from the store or stored after
/// running, prepared with the run.
pub struct ScriptShare {
    session: Arc<Session>,
    /// The unit's directory, holding `out/` and `run/`.
    unit_dir: PathBuf,
    out_dir: PathBuf,
    script: PathBuf,
    pkg_root: PathBuf,
    /// The files of a path package; `None` for a package from a registry
    /// or git, which never changes.
    package_files: Option<Vec<PathBuf>>,
    /// Whether the package is from a registry or git, and unpacked where
    /// nothing changes it.
    immutable: bool,
    /// The run, as `cargo crateshare why` names it.
    label: String,
}

/// The sharing of a build script run, planned by [`ScriptPlan::plan`] once
/// the run is known to happen: a build whose runs are all fresh opens no
/// session and lists no package.
#[derive(Clone, Default)]
pub struct ScriptPlan(Arc<Mutex<Option<ScriptShare>>>);

impl ScriptPlan {
    pub fn plan(
        &self,
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        script: &Path,
        out_dir: &Path,
    ) -> CargoResult<()> {
        *self.0.lock().unwrap() = ScriptShare::plan(build_runner, unit, script, out_dir)?;
        Ok(())
    }

    pub fn take(&self) -> Option<ScriptShare> {
        self.0.lock().unwrap().take()
    }
}

/// A build script run about to happen or be restored.
pub struct ScriptStarted {
    share: ScriptShare,
    pre_key: Key,
    restored: Option<Output>,
    _lock: Option<UnitLock>,
    snapshot: Snapshot,
    /// When the run started: inputs the snapshot does not cover must not
    /// have changed since.
    since: SystemTime,
    /// The variables [`ScriptShare::start`] set for C compilers, and what
    /// they were before.
    added: Vec<(String, Option<OsString>)>,
    /// Whether the script failed with them and ran again without.
    retried: bool,
}

impl ScriptShare {
    /// Prepares sharing the run of `unit`'s build script, the program
    /// `script` writing into `out_dir`, if its package is one whose runs
    /// are shared.
    pub fn plan(
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        script: &Path,
        out_dir: &Path,
    ) -> CargoResult<Option<ScriptShare>> {
        let Some(session) = Session::get(build_runner)? else {
            return Ok(None);
        };
        if session
            .private_profiles
            .iter()
            .any(|p| p.as_str() == unit.profile.name.as_str())
        {
            return Ok(None);
        }
        let name = unit.pkg.name();
        let versioned = format!("{name}@{}", unit.pkg.version());
        let named = |list: &[String], all: bool| {
            list.iter()
                .any(|n| *n == name.as_str() || *n == versioned || (all && n == "*"))
        };
        let label = format!(
            "{} {} (build script run)",
            unit.pkg.name(),
            unit.pkg.version()
        );
        let source = unit.pkg.package_id().source_id();
        let immutable =
            (source.is_registry() || source.is_git()) && session.is_immutable(unit.pkg.root());
        if named(&session.unshared_build_scripts, true) {
            let why = "its package is in `crateshare.unshared-build-scripts`";
            session.compiled(&label, why.to_owned());
            return Ok(None);
        }
        if !immutable && !named(&session.build_scripts, false) {
            let why = "its package is not in `crateshare.build-scripts`";
            session.compiled(&label, why.to_owned());
            return Ok(None);
        }
        let Some(unit_dir) = out_dir.parent() else {
            return Ok(None);
        };
        let package_files = if unit.pkg.package_id().source_id().is_path() {
            let Ok(files) = crate::sources::path::list_files(&unit.pkg, build_runner.bcx.gctx)
            else {
                return Ok(None);
            };
            Some(
                files
                    .into_iter()
                    .filter(|e| e.is_file())
                    .map(|e| e.into_path_buf())
                    .collect(),
            )
        } else {
            None
        };
        Ok(Some(ScriptShare {
            session,
            unit_dir: unit_dir.to_path_buf(),
            out_dir: out_dir.to_path_buf(),
            script: program_file(script),
            pkg_root: unit.pkg.root().to_path_buf(),
            package_files,
            immutable,
            label,
        }))
    }

    /// Run just before the build script would: restores the run from the
    /// store if it holds one from the same inputs. Otherwise, holds the
    /// run's lock and records its known inputs for
    /// [`ScriptStarted::finish`]. `None` if the run cannot be keyed.
    ///
    /// Also has C compilers write this checkout's paths as rustc does, see
    /// [`ScriptShare::add_prefix_map`]; the key is made before.
    pub fn start(self, cmd: &mut ProcessBuilder) -> Option<ScriptStarted> {
        let Some(pre_key) = self.pre_key(cmd) else {
            self.session
                .count(|r| *r.not_published.entry("not keyable").or_default() += 1);
            self.session
                .compiled(&self.label, "its inputs cannot be keyed".to_owned());
            return None;
        };
        // 恢复前就加上：脚本声明过的这些变量，复核时要和入库时一样带着它们
        let added = self.add_prefix_map(cmd);
        let mut why = match self.restore(&pre_key, cmd) {
            Restore::Done(output) => {
                return Some(self.started(pre_key, Some(output), None, added));
            }
            // 旧 OUT_DIR 留在备份里没挪回去：不再恢复，免得下一次替换清掉备份
            Restore::Stop => {
                let why = "the previous OUT_DIR could not be put back".to_owned();
                self.session.compiled(&self.label, why);
                return Some(self.started(pre_key, None, None, added));
            }
            Restore::Missed(why) => why,
        };
        let lock = self.session.store.lock(&pre_key).ok();
        if lock.as_ref().is_some_and(|l| l.waited) {
            // 另一个构建刚跑完同一个构建脚本：多半已经入库
            match self.restore(&pre_key, cmd) {
                Restore::Done(output) => {
                    return Some(self.started(pre_key, Some(output), None, added));
                }
                Restore::Missed(again) => why = again,
                Restore::Stop => {}
            }
        }
        self.session.compiled(&self.label, why);
        Some(self.started(pre_key, None, lock, added))
    }

    /// Adds `-ffile-prefix-map` for this checkout's paths, mapped as for
    /// rustc's `--remap-path-prefix`, to the flags the `cc` crate gives the C
    /// and C++ compilers that take it: to each of `CFLAGS_<target>`,
    /// `CFLAGS_<target with _>`, `HOST_`/`TARGET_CFLAGS` and `CFLAGS` already
    /// set, else to `CFLAGS_<target with _>` alone, which only `cc` reads
    /// (`configure` scripts given `CFLAGS` would drop their defaults), and
    /// the same for `CXXFLAGS`. Objects compiled from `OUT_DIR` then do not
    /// name this checkout, and the run can be stored. Only debug info and
    /// `__FILE__` change. Not added when a path holds spaces, which `cc`
    /// would split. Returns the variables set and their values before.
    fn add_prefix_map(&self, cmd: &mut ProcessBuilder) -> Vec<(String, Option<OsString>)> {
        let session = &self.session;
        let roots = &session.roots;
        let mut maps = Vec::new();
        for (from, to) in &session.remap {
            // 构建目录在副本里面时，映射副本根就够了
            if from != roots.checkout() && from.starts_with(roots.checkout()) {
                continue;
            }
            let Some(from) = from.to_str() else {
                return Vec::new();
            };
            if from.contains(char::is_whitespace) || to.contains(char::is_whitespace) {
                return Vec::new();
            }
            maps.push(format!("-ffile-prefix-map={from}={to}"));
        }
        let Some(compilers) = compilers(cmd).filter(|_| !maps.is_empty()) else {
            return Vec::new();
        };
        let flags = maps.join(" ");
        let get = |name: &str| cmd.get_env(name).and_then(|v| v.into_string().ok());
        let target = get("TARGET").unwrap_or_default();
        let host = get("HOST").unwrap_or_default();
        let under = target.replace('-', "_");
        let kind = if target == host { "HOST" } else { "TARGET" };
        let mut added = Vec::new();
        for (var, compiler) in compilers {
            // cl.exe 不认 -ffile-prefix-map
            let Compiler::Program(program) = compiler else {
                continue;
            };
            let (flags_var, cxx) = if var == "CC" {
                ("CFLAGS", false)
            } else {
                ("CXXFLAGS", true)
            };
            if !takes_prefix_map(session, cmd, &program, cxx) {
                continue;
            }
            let names = [
                format!("{flags_var}_{target}"),
                format!("{flags_var}_{under}"),
                format!("{kind}_{flags_var}"),
                flags_var.to_owned(),
            ];
            let set: Vec<(String, OsString)> = names
                .iter()
                .filter_map(|n| Some((n.clone(), cmd.get_env(n)?)))
                .collect();
            if set.is_empty() {
                cmd.env(&names[1], &flags);
                added.push((names[1].clone(), None));
            }
            for (name, before) in set {
                let mut value = before.clone();
                value.push(" ");
                value.push(&flags);
                cmd.env(&name, value);
                added.push((name, Some(before)));
            }
        }
        added
    }

    fn started(
        self,
        pre_key: Key,
        restored: Option<Output>,
        lock: Option<UnitLock>,
        added: Vec<(String, Option<OsString>)>,
    ) -> ScriptStarted {
        let mut snapshot = Snapshot::new();
        if restored.is_none() {
            let session = &self.session;
            let known = session.store.known_inputs(&pre_key);
            let listed = session.store.entries(&pre_key);
            let listed = listed
                .iter()
                .flat_map(|e| e.manifest.inputs.iter().map(|i| &i.path));
            for path in known.iter().chain(listed) {
                let path = session.roots.denormalize_path(path);
                if path.is_dir() {
                    for file in walk_files(&path) {
                        session.snapshot_add(&mut snapshot, &file);
                    }
                    // 子目录也记下：没有文件的子目录在运行中出现或消失也算改动
                    for dir in walk_dirs(&path) {
                        session.snapshot_add(&mut snapshot, &dir);
                    }
                }
                session.snapshot_add(&mut snapshot, &path);
            }
            for file in self.package_files.iter().flatten() {
                session.snapshot_add(&mut snapshot, file);
            }
        }
        ScriptStarted {
            share: self,
            pre_key,
            restored,
            _lock: lock,
            snapshot,
            since: SystemTime::now(),
            added,
            retried: false,
        }
    }

    /// The key of the run before its inputs are known.
    fn pre_key(&self, cmd: &ProcessBuilder) -> Option<Key> {
        let session = &self.session;
        let roots = &session.roots;
        let norm = |s: &OsStr| -> Option<String> { Some(roots.normalize(s.to_str()?)) };
        let mut h = KeyHasher::new("crateshare build script run");
        h.str(&session.rustc_version);
        h.key(&program_key(session, &self.script)?);
        h.str(&norm(self.pkg_root.as_os_str())?);
        if let Some(cwd) = cmd.get_cwd() {
            h.str(&norm(cwd.as_os_str())?);
        }
        for (name, value) in cmd.get_envs() {
            if VOLATILE_ENV.contains(&name.as_str()) || name == "NUM_JOBS" {
                continue;
            }
            h.str(name);
            match value {
                Some(v) => h.str(&norm(v)?),
                None => h.str("\u{0}unset"),
            };
        }
        h.str("\u{0}inherited");
        for (name, value) in &session.tool_env {
            if cmd.get_envs().contains_key(name) {
                continue;
            }
            h.str(name);
            if name == "PATH" {
                h.str(&roots.normalize(session.path_programs(value)));
            } else {
                h.str(&roots.normalize(value));
            }
        }
        h.str(&toolchain(session, cmd)?);
        Some(h.finish())
    }

    /// Restores the newest entry of `pre_key` whose inputs match this
    /// checkout, returning what the script printed.
    fn restore(&self, pre_key: &Key, cmd: &ProcessBuilder) -> Restore {
        let session = &self.session;
        let mut miss = None;
        for entry in session.store.entries(pre_key) {
            if let Err(why) = self.verify(&entry, cmd) {
                miss.get_or_insert(why);
                continue;
            }
            let m = &entry.manifest;
            let origin = Origin::Restored(session.store.id().to_owned());
            let record = self.record(&m.files, m.provenance.clone(), Some(&entry), origin);
            // 记不下来源就不恢复：清库后找不到它，会一直用下去
            if !session.record(&self.unit_dir, record) {
                return Restore::Missed("where it would come from cannot be recorded".to_owned());
            }
            session.store.mark_used(&entry.dir);
            match self.restore_entry(&entry) {
                Ok(output) => {
                    session.count(|r| r.restored += 1);
                    debug!(
                        "crateshare: restored build script run {}",
                        entry.dir.display()
                    );
                    return Restore::Done(output);
                }
                // 换下一个条目；都不行就照常运行，OUT_DIR 没有动过
                Err(RestoreFailed::Untouched(e)) => {
                    debug!("crateshare: cannot restore {}: {e}", entry.dir.display());
                    miss.get_or_insert_with(|| "the stored run cannot be restored".to_owned());
                }
                // 旧的 OUT_DIR 挪不回去了：留着备份，不再试别的条目（下一次会先清掉备份所在的位置）
                Err(RestoreFailed::Displaced(e, aside)) => {
                    // 脚本照常运行，它和 Cargo 一样预期 OUT_DIR 已经建好
                    let _ = fs::create_dir_all(&self.out_dir);
                    debug!(
                        "crateshare: cannot restore {}: {e}; the previous OUT_DIR is in {}",
                        entry.dir.display(),
                        aside.display()
                    );
                    return Restore::Stop;
                }
            }
        }
        Restore::Missed(miss.unwrap_or_else(|| super::NOT_STORED.to_owned()))
    }

    /// Whether every input `entry` lists is in the same state here, and
    /// every variable it declared has the same value.
    fn verify(&self, entry: &Entry, cmd: &ProcessBuilder) -> Result<(), String> {
        let session = &self.session;
        let m = &entry.manifest;
        if m.bound.is_some() {
            return Err("the stored run names another checkout's path".to_owned());
        }
        // 脚本探到的系统路径（库目录、头文件）后来没了，比如系统库升级了：重跑再探一次
        for line in &m.stdout {
            if let Some(path) = printed_path(line) {
                let path = session.roots.denormalize_path(path);
                let ours = path.starts_with(session.roots.checkout())
                    || path.starts_with(session.roots.build());
                if path.is_absolute() && !ours && !path.exists() {
                    return Err(format!(
                        "`{}`, which its run printed, is gone",
                        path.display()
                    ));
                }
            }
        }
        for input in &m.inputs {
            let path = session.roots.denormalize_path(&input.path);
            let same = match &input.hash {
                // 只核存在的输入必须还在不可变目录里：旧规则下记的可能不是
                None => path.exists() && session.is_immutable(&path),
                Some(state) if state.starts_with(PACKAGE_PREFIX) => {
                    self.package_state().as_ref() == Some(state)
                }
                Some(state) => self.state(&path).as_ref() == Some(state),
            };
            if !same {
                debug!(
                    "crateshare: {} differs from {}",
                    path.display(),
                    entry.dir.display()
                );
                return Err(session.differs(&path));
            }
        }
        for (name, value) in &m.env {
            let now = match cmd.get_env(name) {
                Some(v) => match v.to_str() {
                    Some(s) => Some(session.roots.normalize(s)),
                    None => return Err(format!("the environment variable `{name}` is not UTF-8")),
                },
                None => None,
            };
            if now != *value {
                return Err(format!("the environment variable `{name}` differs"));
            }
        }
        Ok(())
    }

    /// The state of an input path: the content hash of a file, the names and
    /// contents of the files below a directory, or that it does not exist.
    /// Links and other special files below a directory are not supported:
    /// `None`.
    fn state(&self, path: &Path) -> Option<String> {
        if path.is_dir() {
            let mut lines = Vec::new();
            let mut stack = vec![path.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let name = |p: &Path| Some(p.strip_prefix(path).ok()?.to_str()?.replace('\\', "/"));
                let mut empty = true;
                for entry in fs::read_dir(&dir).ok()? {
                    let entry = entry.ok()?;
                    empty = false;
                    let kind = entry.file_type().ok()?;
                    let p = entry.path();
                    if kind.is_dir() {
                        stack.push(p);
                    } else if kind.is_file() {
                        let hash = self.session.hash(&p)?.0.to_hex();
                        lines.push(format!("{}\t{hash}", name(&p)?));
                    } else {
                        return None;
                    }
                }
                if empty && dir != path {
                    lines.push(format!("{}/", name(&dir)?));
                }
            }
            lines.sort();
            let listing = hash_bytes(lines.join("\n").as_bytes());
            return Some(format!("{DIR_PREFIX}{}", listing.to_hex()));
        }
        if !path.exists() {
            return Some(ABSENT.to_owned());
        }
        Some(self.session.hash(path)?.0.to_hex())
    }

    /// The names of the files of a path package, relative to its root.
    fn package_state(&self) -> Option<String> {
        let mut names = self
            .package_files
            .as_ref()?
            .iter()
            .map(|f| {
                Some(
                    f.strip_prefix(&self.pkg_root)
                        .ok()?
                        .to_str()?
                        .replace('\\', "/"),
                )
            })
            .collect::<Option<Vec<_>>>()?;
        names.sort();
        let listing = hash_bytes(names.join("\n").as_bytes());
        Some(format!("{PACKAGE_PREFIX}{}", listing.to_hex()))
    }

    /// Replaces `OUT_DIR` with clones of the files of `entry`, checking each
    /// against the content hash the entry lists.
    fn restore_entry(&self, entry: &Entry) -> Result<Output, RestoreFailed> {
        let session = &self.session;
        let m = &entry.manifest;
        // 先在旁边的临时目录里恢复并核对，全对了再整个换掉 OUT_DIR：
        // 本副本以前跑出来的旧文件不留下，恢复失败时 OUT_DIR 也原样不动
        let staged = self
            .unit_dir
            .join(format!("out.restoring-{}", std::process::id()));
        let _ = fs::remove_dir_all(&staged);
        let filled = (|| {
            fs::create_dir_all(&staged)?;
            let mut keys = Vec::new();
            let mut checked = BTreeMap::new();
            for (name, hex) in &m.files {
                let dst = staged.join(name);
                let before = Stat::of(&entry.file(name))?;
                entry.restore_file(name, &dst)?;
                filetime::set_file_mtime(&dst, FileTime::now())?;
                let (key, hashed_at) = restored_key(entry, name, hex, &dst)?;
                if Stat::of(&entry.file(name))? == before {
                    checked.insert(name.clone(), before);
                }
                keys.push((name, key, hashed_at));
            }
            // 旧条目没有 stat：这次核对过的记下来，下次不用重读
            let _ = entry.save_stats(checked);
            Ok(keys)
        })();
        let keys = match filled {
            Ok(keys) => keys,
            Err(e) => {
                let _ = fs::remove_dir_all(&staged);
                return Err(RestoreFailed::Untouched(e));
            }
        };
        // 替换可以回滚：旧目录先挪到一边，新目录改名失败就挪回去；挪不回去时留着备份并停下
        let aside = self
            .unit_dir
            .join(format!("out.replaced-{}", std::process::id()));
        let _ = fs::remove_dir_all(&aside);
        let moved = match fs::rename(&self.out_dir, &aside) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => {
                let _ = fs::remove_dir_all(&staged);
                return Err(RestoreFailed::Untouched(e));
            }
        };
        if let Err(e) = fs::rename(&staged, &self.out_dir) {
            let _ = fs::remove_dir_all(&staged);
            if moved {
                if let Err(back) = fs::rename(&aside, &self.out_dir) {
                    return Err(RestoreFailed::Displaced(
                        io::Error::other(format!("{e}; moving it back: {back}")),
                        aside,
                    ));
                }
            }
            return Err(RestoreFailed::Untouched(e));
        }
        if moved {
            let _ = fs::remove_dir_all(&aside);
        }
        // 已经换好了：记不进内容索引只是下次要重新算哈希，不算恢复失败
        let mut index = session.index.write().unwrap();
        for (name, key, hashed_at) in keys {
            let dst = self.out_dir.join(name);
            if let Ok(stat) = Stat::of(&dst) {
                index.remember(&dst, stat, key, hashed_at);
            }
        }
        drop(index);
        let text = |v: &[String]| {
            let mut s = v
                .iter()
                .map(|l| session.roots.denormalize(l))
                .collect::<Vec<_>>()
                .join("\n");
            if !s.is_empty() {
                s.push('\n');
            }
            s.into_bytes()
        };
        Ok(Output {
            status: Default::default(),
            stdout: text(&m.stdout),
            stderr: text(&m.stderr),
        })
    }

    /// The record of the unit for `<build-dir>/crateshare/units.json`. Its
    /// outputs include the script's stdout as Cargo keeps it, so removing
    /// them makes Cargo run the script again.
    fn record(
        &self,
        files: &[(String, String)],
        provenance: Provenance,
        entry: Option<&Entry>,
        origin: Origin,
    ) -> UnitRecord {
        let mut outputs: Vec<(String, String)> = files
            .iter()
            .map(|(name, hex)| (format!("out/{name}"), hex.clone()))
            .collect();
        outputs.push(("run/stdout".to_owned(), String::new()));
        UnitRecord {
            outputs,
            deps: Vec::new(),
            entry: entry.map(|e| e.dir.to_string_lossy().into_owned()),
            provenance,
            origin,
        }
    }
}

impl ScriptStarted {
    /// What the script printed, when the run was restored instead of run.
    pub fn restored(&self) -> Option<&Output> {
        self.restored.as_ref()
    }

    /// Stores the run after the script succeeded. Never fails the build: a
    /// run that cannot be stored only runs again elsewhere.
    /// Takes back what [`ScriptShare::start`] added for C compilers, after
    /// the script failed with it: it runs again without, and that run is not
    /// stored. `false` when nothing was added.
    pub fn without_prefix_map(&mut self, cmd: &mut ProcessBuilder) -> bool {
        if self.added.is_empty() {
            return false;
        }
        for (name, before) in self.added.drain(..) {
            match before {
                Some(v) => cmd.env(&name, v),
                None => cmd.env_remove(&name),
            };
        }
        self.retried = true;
        true
    }

    pub fn finish(self, cmd: &ProcessBuilder, output: &Output, parsed: &BuildOutput) {
        if self.restored.is_some() {
            return;
        }
        let session = Arc::clone(&self.share.session);
        if self.retried {
            session.count(|r| {
                *r.not_published
                    .entry("failed with the file prefix map")
                    .or_default() += 1
            });
            return;
        }
        let reason = match self.publish(cmd, output, parsed) {
            Ok(Ok(new)) => {
                if new {
                    session.count(|r| r.published += 1);
                } else {
                    session.count(|r| *r.not_published.entry("already stored").or_default() += 1);
                }
                return;
            }
            Ok(Err(reason)) => reason,
            Err(e) => {
                debug!("crateshare: cannot store a build script run: {e}");
                "error"
            }
        };
        session.count(|r| *r.not_published.entry(reason).or_default() += 1);
        // 这次是本地跑的：盖掉以前从库里恢复的记录，清库时不必再跑
        let share = &self.share;
        let record = share.record(&[], session.built_here(), None, Origin::Compiled);
        session.record(&share.unit_dir, record);
    }

    /// Whether the stored entry is new, or why the run is not stored.
    fn publish(
        &self,
        cmd: &ProcessBuilder,
        output: &Output,
        parsed: &BuildOutput,
    ) -> CargoResult<Result<bool, &'static str>> {
        let share = &self.share;
        let session = &share.session;
        let roots = &session.roots;
        let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
            return Ok(Err("non-UTF-8 output"));
        };
        let Ok(stderr) = std::str::from_utf8(&output.stderr) else {
            return Ok(Err("non-UTF-8 output"));
        };

        // 声明了读哪些文件、哪些变量，就只核这些；什么都没声明时和 Cargo 一样看整个包，
        // 连同包里有哪些文件。声明用 Cargo 自己解析的，两边认的输入才一致
        let mut paths: Vec<PathBuf> = parsed
            .rerun_if_changed
            .iter()
            .map(|p| cargo_util::paths::normalize_path(&share.pkg_root.join(p)))
            .collect();
        let vars = parsed.rerun_if_env_changed.clone();
        let mut inputs = Vec::new();
        if paths.is_empty() && vars.is_empty() && share.immutable {
            // 注册表和 git 来源的包不会变：整个包就是一个不变的输入，和 Cargo 一样不再重跑
            inputs.push(Input {
                path: roots.normalize(&share.pkg_root.to_string_lossy()),
                hash: None,
            });
        } else if paths.is_empty() && vars.is_empty() {
            let (Some(files), Some(state)) = (&share.package_files, share.package_state()) else {
                return Ok(Err("an input cannot be read"));
            };
            paths.extend(files.iter().cloned());
            inputs.push(Input {
                path: roots.normalize(&share.pkg_root.to_string_lossy()),
                hash: Some(state),
            });
        }
        paths.sort();
        paths.dedup();

        let mut seen = Vec::new();
        // 运行前快照没覆盖到的（第一次见的路径、目录里新出现的文件）：改用变更时间核
        let mut unseen = Vec::new();
        let mut changed = false;
        for path in &paths {
            let Some(spelled) = path.to_str() else {
                return Ok(Err("non-UTF-8 path"));
            };
            let normalized = roots.normalize(spelled);
            if session.is_immutable(path) {
                inputs.push(Input {
                    path: normalized,
                    hash: None,
                });
                continue;
            }
            seen.push(normalized.clone());
            if !self.snapshot.covers(path) {
                unseen.push(path.clone());
                // 没文件的子目录在运行中出现或消失也算改动
                unseen.extend(walk_dirs(path));
            }
            let files = if path.is_dir() {
                walk_files(path)
            } else if path.exists() {
                vec![path.clone()]
            } else {
                Vec::new()
            };
            for file in &files {
                if !self.snapshot.covers(file) {
                    unseen.push(file.clone());
                } else if session.hash(file).map(|(_, stat)| stat) != self.snapshot.stat(file) {
                    debug!(
                        "crateshare: {} changed while the build script ran",
                        file.display()
                    );
                    changed = true;
                }
            }
            let Some(state) = share.state(path) else {
                return Ok(Err("an input cannot be read"));
            };
            inputs.push(Input {
                path: normalized,
                hash: Some(state),
            });
        }
        session.store.remember_inputs(&self.pre_key, &seen)?;
        // 内容已经在上面读过：核在读之后，读到的就是运行时的
        if let Some(path) = changed_since(&unseen, self.since) {
            debug!(
                "crateshare: {} changed while the build script ran, or just before",
                path.display()
            );
            return Ok(Err("inputs changed while running or just before"));
        }
        if let Some(path) = self.snapshot.changed() {
            debug!(
                "crateshare: {} changed while the build script ran",
                path.display()
            );
            return Ok(Err("inputs changed while running"));
        }
        if changed {
            return Ok(Err("inputs changed while running"));
        }
        let mut env = Vec::new();
        for name in vars {
            let value = match cmd.get_env(&name) {
                Some(v) => match v.to_str() {
                    Some(s) => Some(roots.normalize(s)),
                    None => return Ok(Err("non-UTF-8 environment")),
                },
                None => None,
            };
            env.push((name, value));
        }
        env.sort();
        env.dedup();

        // 交给 rustc 的变量指向的文件不在条目里：只有 OUT_DIR、不可变来源，
        // 以及回放时会换成对方路径的本副本源码（构建目录除外）可以
        for (_, value) in &parsed.env {
            let path = Path::new(value);
            let elsewhere = path.is_absolute()
                && path.exists()
                && !path.starts_with(&share.out_dir)
                && !session.is_immutable(path)
                && (path.starts_with(roots.build())
                    || roots.store().is_some_and(|s| path.starts_with(s))
                    || !path.starts_with(roots.checkout()));
            if elsewhere {
                return Ok(Err("an output names a path outside OUT_DIR"));
            }
        }
        if let Some(reason) = unsupported_outputs(&share.out_dir) {
            return Ok(Err(reason));
        }
        // OUT_DIR 里的文件写着本副本或构建目录的绝对路径时，别的副本用不了
        let names = roots_spelled(roots.checkout(), roots.build());
        let staging = session.store.stage()?;
        let mut files = Vec::new();
        for file in walk_files(&share.out_dir) {
            let Some(name) = file
                .strip_prefix(&share.out_dir)
                .ok()
                .and_then(Path::to_str)
                .map(|n| n.replace('\\', "/"))
            else {
                staging.discard();
                return Ok(Err("non-UTF-8 path"));
            };
            let bytes = fs::read(&file)?;
            if names.iter().any(|n| contains(&bytes, n.as_bytes())) {
                staging.discard();
                return Ok(Err("an output names the checkout"));
            }
            staging.add_bytes(&name, &bytes)?;
            files.push((name, hash_bytes(&bytes).to_hex()));
        }
        if let Some(path) = self.snapshot.changed() {
            debug!(
                "crateshare: {} changed while the build script ran",
                path.display()
            );
            staging.discard();
            return Ok(Err("inputs changed while running"));
        }
        files.sort();

        let lines = |s: &str| s.lines().map(|l| roots.normalize(l)).collect();
        let manifest = Manifest {
            format: crateshare_store::FORMAT,
            pre_key: self.pre_key.to_hex(),
            inputs,
            env,
            bound: None,
            bound_by: None,
            files,
            dep_info: None,
            stdout: lines(stdout),
            stderr: lines(stderr),
            provenance: session.built_here(),
        };
        let (dir, new) = session.store.publish(staging, &manifest)?;
        if new {
            session.stored(&dir);
        }
        debug!(
            "crateshare: stored build script run {} (new: {new})",
            dir.display()
        );
        let entry = Entry {
            dir,
            manifest: manifest.clone(),
            stats: Default::default(),
        };
        let record = share.record(
            &manifest.files,
            manifest.provenance.clone(),
            Some(&entry),
            Origin::Compiled,
        );
        session.record(&share.unit_dir, record);
        Ok(Ok(new))
    }
}

/// What trying to restore a run came to.
enum Restore {
    Done(Output),
    /// Why no stored run was restored.
    Missed(String),
    /// `OUT_DIR` is kept aside and could not be moved back: not to be tried
    /// again in this build.
    Stop,
}

/// Why a stored run could not be restored.
enum RestoreFailed {
    /// `OUT_DIR` is as it was: another entry may be tried.
    Untouched(io::Error),
    /// `OUT_DIR` was moved aside, to this directory, and could not be moved
    /// back: nothing more is tried, so that it is kept.
    Displaced(io::Error, PathBuf),
}

/// Every directory below `dir`.
fn walk_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                out.push(entry.path());
                stack.push(entry.path());
            }
        }
    }
    out
}

/// Why the files of `out_dir` cannot be stored as they are: links, other
/// special files, empty directories, or executables, which an entry does not
/// hold.
fn unsupported_outputs(out_dir: &Path) -> Option<&'static str> {
    let mut stack = vec![out_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(list) = fs::read_dir(&dir) else {
            return Some("an output cannot be read");
        };
        let mut empty = true;
        for entry in list {
            let Ok(entry) = entry else {
                return Some("an output cannot be read");
            };
            empty = false;
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(entry.path()),
                Ok(t) if t.is_file() => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if entry
                            .metadata()
                            .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
                        {
                            return Some("an output is executable");
                        }
                    }
                }
                _ => return Some("an output is a link or special file"),
            }
        }
        if empty && dir != out_dir {
            return Some("an output is an empty directory");
        }
    }
    None
}

/// The spellings of the checkout and build roots an output may hold: as
/// given and resolved, and on Windows with either separator.
fn roots_spelled(checkout: &Path, build: &Path) -> Vec<String> {
    spelled(&[checkout, build])
}

/// The spellings of `dirs` an output may hold: as given and resolved, and
/// on Windows with either separator.
pub(super) fn spelled(dirs: &[&Path]) -> Vec<String> {
    let mut out = Vec::new();
    for root in dirs.iter().copied() {
        let resolved = fs::canonicalize(root).ok();
        for p in std::iter::once(root).chain(resolved.as_deref()) {
            let s = p.to_string_lossy().into_owned();
            if cfg!(windows) {
                let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned();
                out.push(s.replace('\\', "/"));
                out.push(s.replace('\\', "\\\\"));
                out.push(s);
            } else {
                out.push(s);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The content key of the build script program at `path`, as the key of
/// its run holds it. On Windows, without what the linker writes anew each
/// time it links (see [`super::pe`]), so the same program linked in two
/// checkouts has one key.
fn program_key(session: &Session, path: &Path) -> Option<Key> {
    if !cfg!(windows) {
        return Some(session.hash(path)?.0);
    }
    let mut bytes = fs::read(path).ok()?;
    super::pe::clear_link_stamps(&mut bytes);
    Some(hash_bytes(&bytes))
}

/// The file of the program Cargo runs as `path`: on Windows, Cargo names
/// it without `.exe`, which the system adds when it starts it.
fn program_file(path: &Path) -> PathBuf {
    if path.extension().is_some() {
        return path.to_path_buf();
    }
    let mut file = path.as_os_str().to_owned();
    file.push(std::env::consts::EXE_SUFFIX);
    PathBuf::from(file)
}

/// Whether `needle` occurs in `haystack`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && memchr::memmem::find(haystack, needle).is_some()
}
