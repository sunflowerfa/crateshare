//! Tests for sharing build units between the checkouts of a project.
//!
//! Every test makes two identical checkouts, `a/foo` and `b/foo`, sharing a
//! store configured in `.cargo/config.toml` above both.

use std::fs;
use std::path::Path;

use crate::prelude::*;
use crate::utils::cargo_exe;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, ProjectBuilder, paths, project_in, rustc_host};

const MANIFEST: &str = r#"
    [package]
    name = "foo"
    version = "0.1.0"
    edition = "2021"

    [dependencies]
    bar = { path = "bar" }

    [profile.dist]
    inherits = "release"
"#;

const BAR_MANIFEST: &str = r#"
    [package]
    name = "bar"
    version = "0.1.0"
    edition = "2021"
"#;

const MAIN: &str = r#"fn main() { println!("{}", bar::greet()); }"#;
const BAR: &str = r#"pub fn greet() -> &'static str { "hello" }"#;

fn checkout(dir: &str, files: &[(&str, &str)]) -> Project {
    let mut p: ProjectBuilder = project_in(dir)
        .file("Cargo.toml", MANIFEST)
        .file("src/main.rs", MAIN)
        .file("bar/Cargo.toml", BAR_MANIFEST)
        .file("bar/src/lib.rs", BAR);
    for (path, body) in files {
        p = p.file(path, body);
    }
    p.build()
}

/// Two checkouts of the same project and a store shared by them.
fn checkouts(files: &[(&str, &str)]) -> (Project, Project) {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\n",
    )
    .unwrap();
    (checkout("a", files), checkout("b", files))
}

fn shared(p: &Project, args: &str) -> Execs {
    let mut e = p.cargo(args);
    e.env("CRATESHARE", "1");
    e
}

/// The units the last build of `p` restored and stored.
fn report(p: &Project) -> (u64, u64) {
    let text = fs::read_to_string(p.root().join("target/crateshare/last-build.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    (
        v["restored"].as_u64().unwrap(),
        v["published"].as_u64().unwrap(),
    )
}

/// Long enough for files written before it to count as older than a run
/// started after: file times may lag the clock by two seconds.
fn wait_past_stamp_slack() {
    std::thread::sleep(std::time::Duration::from_millis(2300));
}

/// The record of the last build of `p`.
fn last_build(p: &Project) -> serde_json::Value {
    let text = fs::read_to_string(p.root().join("target/crateshare/last-build.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Why the last build of `p` stored what it did not, as it says.
fn not_stored(p: &Project) -> String {
    let text = fs::read_to_string(p.root().join("target/crateshare/last-build.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    v["not_published"].to_string()
}

fn run(p: &Project, profile: &str) -> String {
    let bin = p.root().join("target").join(profile).join("foo");
    let out = std::process::Command::new(bin).output().unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[cargo_test]
fn restores_units_built_in_another_checkout() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    assert_eq!(report(&a), (0, 2));
    shared(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    assert_eq!(run(&b, "debug"), "hello\n");

    // 恢复出来的单元在本副本里是新鲜的
    shared(&b, "build")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
}

#[cargo_test]
fn units_built_for_a_target_are_shared() {
    // 带 `--target` 时 rustc 还会收到一个本机产物目录，多半不存在：不能因此整个单元不共享。
    // 目标就用本机的，不用装交叉编译工具链也走这条路
    let files = [
        (
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                bar = { path = "bar" }
                mac = { path = "mac" }
            "#,
        ),
        (
            "src/main.rs",
            r#"fn main() { println!("{} {}", bar::greet(), mac::seven!()); }"#,
        ),
        (
            "mac/Cargo.toml",
            r#"
                [package]
                name = "mac"
                version = "0.1.0"
                edition = "2021"

                [lib]
                proc-macro = true
            "#,
        ),
        (
            "mac/src/lib.rs",
            r#"
                #[proc_macro]
                pub fn seven(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                    "7".parse().unwrap()
                }
            "#,
        ),
    ];
    let (a, b) = checkouts(&files);
    let target = rustc_host();
    let build = format!("build --target {target}");
    let built = format!("{target}/debug");
    shared(&a, &build).run();
    assert_eq!(report(&a), (0, 3), "{}", not_stored(&a));
    shared(&b, &build).run();
    assert_eq!(report(&b), (3, 0), "{}", not_stored(&b));
    assert_eq!(run(&b, &built), "hello 7\n");

    // 依赖改了，用它的单元要跟着重编，不能拿旧的
    b.change_file("bar/src/lib.rs", &BAR.replace("hello", "changed"));
    shared(&b, &build).run();
    assert_eq!(run(&b, &built), "changed 7\n");
}

#[cargo_test]
fn sibling_repositories_are_shared() {
    // 工作区在 app/，路径依赖在工作区外的 engine/：metadata 要按副本根算，
    // `-p tool` 时 engine 不在解析结果里，副本根也不能变
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\n",
    )
    .unwrap();
    let make = |dir: &str| {
        project_in(dir)
            .file(
                "app/Cargo.toml",
                r#"
                [workspace]
                members = ["main", "tool"]
                "#,
            )
            .file(
                "app/main/Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                engine = { path = "../../engine" }
                "#,
            )
            .file(
                "app/main/src/main.rs",
                r#"fn main() { println!("{}", engine::name()); }"#,
            )
            .file("app/tool/Cargo.toml", &BAR_MANIFEST.replace("bar", "tool"))
            .file("app/tool/src/lib.rs", "")
            .file(
                "engine/Cargo.toml",
                &format!("[workspace]\n{}", BAR_MANIFEST.replace("bar", "engine")),
            )
            .file(
                "engine/src/lib.rs",
                r#"pub fn name() -> &'static str { "engine" }"#,
            )
            .build()
    };
    let (a, b) = (make("a"), make("b"));
    let app_report = |p: &Project| {
        let text =
            fs::read_to_string(p.root().join("app/target/crateshare/last-build.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        (
            v["restored"].as_u64().unwrap(),
            v["published"].as_u64().unwrap(),
        )
    };
    let build = |p: &Project, args: &str| {
        let mut e = p.cargo(args);
        e.cwd(p.root().join("app")).env("CRATESHARE", "1");
        e
    };
    build(&a, "build -p tool").run();
    assert_eq!(app_report(&a), (0, 1));
    build(&a, "build")
        .with_stderr_does_not_contain("[COMPILING] tool [..]")
        .run();
    assert_eq!(app_report(&a), (0, 2));
    build(&b, "build").run();
    assert_eq!(app_report(&b), (3, 0));
}

#[cargo_test]
fn damaged_entries_are_not_restored() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    // 把库里 bar 的 rlib 改坏：恢复时核对哈希不过，b 要自己编
    let mut damaged = 0;
    let mut stack = vec![paths::root().join("store")];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap().flatten() {
            let path = e.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|x| x == "rlib") {
                let mut perm = fs::metadata(&path).unwrap().permissions();
                #[allow(clippy::permissions_set_readonly_false, reason = "damages the entry")]
                perm.set_readonly(false);
                fs::set_permissions(&path, perm).unwrap();
                fs::write(&path, "damaged").unwrap();
                damaged += 1;
            }
        }
    }
    assert_eq!(damaged, 1);
    shared(&b, "build").run();
    // bar 自己编出的 rlib 和 a 原来的一样，程序照样恢复
    assert_eq!(report(&b), (1, 1));
    assert_eq!(run(&b, "debug"), "hello\n");
    // b 编出的 bar 替换了坏条目，再来一个副本两个单元都能恢复
    let c = checkout("c", &[]);
    shared(&c, "build").run();
    assert_eq!(report(&c), (2, 0));
}

#[cargo_test]
fn units_from_a_cleared_store_are_rebuilt() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    shared(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    // 清空共享库（同 `cargo crateshare clear`）：b 从旧库恢复来的单元下次构建要重来
    let root = paths::root();
    fs::rename(root.join("store"), root.join("store-cleared")).unwrap();
    shared(&b, "build").run();
    assert_eq!(report(&b), (0, 2));
    assert_eq!(run(&b, "debug"), "hello\n");
    // a 自己编的单元不受影响
    shared(&a, "build")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
}

#[cargo_test]
fn units_restored_are_rebuilt_when_sharing_is_turned_off() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    shared(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    // 关掉共享就不再有库可核：恢复来的单元照原版重编
    fs::create_dir_all(b.root().join(".cargo")).unwrap();
    fs::write(
        b.root().join(".cargo/config.toml"),
        "[crateshare]\nenabled = false\n",
    )
    .unwrap();
    shared(&b, "build")
        .with_stderr_contains("[COMPILING] bar [..]")
        .with_stderr_contains("[COMPILING] foo [..]")
        .run();
    assert_eq!(run(&b, "debug"), "hello\n");
    shared(&b, "build")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
}

#[cargo_test]
fn edits_rebuild_and_reverts_restore() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    b.change_file(
        "bar/src/lib.rs",
        r#"pub fn greet() -> &'static str { "edited" }"#,
    );
    shared(&b, "build").run();
    assert_eq!(report(&b), (0, 2));
    assert_eq!(run(&b, "debug"), "edited\n");

    b.change_file("bar/src/lib.rs", BAR);
    shared(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    assert_eq!(run(&b, "debug"), "hello\n");

    // 另一个副本做同样的改动，直接用 b 编好的
    a.change_file(
        "bar/src/lib.rs",
        r#"pub fn greet() -> &'static str { "edited" }"#,
    );
    shared(&a, "build").run();
    assert_eq!(report(&a), (2, 0));
    assert_eq!(run(&a, "debug"), "edited\n");
}

#[cargo_test]
fn warnings_are_replayed() {
    let (a, b) = checkouts(&[(
        "bar/src/lib.rs",
        r#"pub fn greet() -> &'static str { let unused = 1; "hello" }"#,
    )]);
    shared(&a, "build")
        .with_stderr_contains("[WARNING] unused variable: `unused`")
        .run();
    shared(&b, "build")
        .with_stderr_contains("[WARNING] unused variable: `unused`")
        .run();
    assert_eq!(report(&b), (2, 0));
}

#[cargo_test]
fn checkout_paths_bind_units() {
    let (a, b) = checkouts(&[(
        "src/main.rs",
        r#"fn main() { println!("{} {}", bar::greet(), env!("CARGO_MANIFEST_DIR")); }"#,
    )]);
    shared(&a, "build").run();
    // 记下是哪个单元、哪个变量带着副本的路径
    let bound = last_build(&a)["bound"].to_string();
    assert!(bound.contains("foo 0.1.0 (bin"), "{bound}");
    assert!(
        bound.contains("the value of `CARGO_MANIFEST_DIR`"),
        "{bound}"
    );
    shared(&b, "build").run();
    // 只有库被恢复：程序里嵌着副本自己的路径
    assert_eq!(report(&b), (1, 1));
    let out = run(&b, "debug").replace('\\', "/");
    assert!(out.ends_with("b/foo\n"), "{out}");
    // b 为什么要自己编，也说明是哪个变量
    let compiled = last_build(&b)["compiled"].to_string();
    assert!(
        compiled.contains(
            "the stored build names another checkout's path: the value of `CARGO_MANIFEST_DIR`"
        ),
        "{compiled}"
    );
}

/// Puts `config` in the `[crateshare]` table beside the store.
fn set_config(config: &str) {
    fs::write(
        paths::root().join(".cargo/config.toml"),
        format!("[crateshare]\nstore = \"store\"\n{config}\n"),
    )
    .unwrap();
}

/// The checkouts of `checkout_paths_bind_units`, with `config` set.
fn bound_checkouts(config: &str) -> (Project, Project) {
    let (a, b) = checkouts(&[(
        "src/main.rs",
        r#"fn main() { println!("{} {}", bar::greet(), env!("CARGO_MANIFEST_DIR")); }"#,
    )]);
    set_config(config);
    (a, b)
}

/// What a build that holds a path of its checkout fails with.
const DENIED: &str = "[ERROR] crateshare: the output of 1 unit names a path inside its checkout, so no other checkout can use it:";

#[cargo_test]
fn denied_checkout_paths_fail_the_build() {
    let (a, b) = bound_checkouts("deny-checkout-paths = true");
    shared(&a, "build")
        .with_status(101)
        .with_stderr_contains(DENIED)
        .with_stderr_contains("  foo 0.1.0 (bin \"foo\"): the value of `CARGO_MANIFEST_DIR`")
        .with_stderr_contains("[..]crateshare.allowed-checkout-paths[..]")
        .run();
    // 库里那份只有 a 能用：从库恢复出来的单元也一样报
    shared(&a, "clean").run();
    shared(&a, "build")
        .with_status(101)
        .with_stderr_contains(DENIED)
        .run();
    assert_eq!(report(&a), (2, 0));
    // b 用不了 a 的那份，自己编出来还是带着路径
    shared(&b, "build")
        .with_status(101)
        .with_stderr_contains(DENIED)
        .run();
}

#[cargo_test]
fn allowed_packages_may_hold_checkout_paths() {
    let (a, _b) = bound_checkouts("deny-checkout-paths = true\nallowed-checkout-paths = [\"bar\"]");
    // 列的是 bar，带着路径的是 foo
    shared(&a, "build")
        .with_status(101)
        .with_stderr_contains("  foo 0.1.0 (bin \"foo\"): [..]")
        .run();
    // 带版本写也行；清掉后从库恢复，也按列表放行
    set_config("deny-checkout-paths = true\nallowed-checkout-paths = [\"foo@0.1.0\"]");
    shared(&a, "clean").run();
    shared(&a, "build").run();
    assert_eq!(report(&a), (2, 0));
    set_config("deny-checkout-paths = true\nallowed-checkout-paths = [\"foo\"]");
    shared(&a, "clean").run();
    shared(&a, "build").run();
}

#[cargo_test]
fn checkout_paths_are_allowed_unless_denied() {
    let (a, _b) = bound_checkouts("");
    // 没开报错时构建照常成功，只提示一行
    shared(&a, "build")
        .with_stderr_contains(
            "[WARNING] crateshare: the output of 1 unit names a path inside this checkout, so no other checkout can reuse it (foo 0.1.0 (bin \"foo\")); [..]deny-checkout-paths = true[..]",
        )
        .run();
    // 哪个变量记在 why 看的记录里
    let bound = last_build(&a)["bound"].to_string();
    assert!(bound.contains("CARGO_MANIFEST_DIR"), "{bound}");
}

#[cargo_test]
fn build_paths_bind_units() {
    // 测试程序运行时用构建目录里的路径：只能在编它的副本里用
    let (a, b) = checkouts(&[(
        "tests/t.rs",
        r#"#[test] fn t() { println!("tmp={}", env!("CARGO_TARGET_TMPDIR")); }"#,
    )]);
    shared(&a, "test --no-run").run();
    shared(&b, "test --no-run").run();
    // 库、程序和程序的单元测试从 a 恢复，集成测试在 b 自己编
    assert_eq!(report(&b), (3, 1));
    shared(&b, "test --test t -- --nocapture")
        .with_stdout_contains("tmp=[ROOT]/b/foo/target/tmp")
        .run();
}

#[cargo_test]
fn dynamic_libraries_bind_units() {
    // macOS 把动态库自己的路径写进 install name，链接它的程序按这个路径找
    let manifest = format!("{BAR_MANIFEST}\n[lib]\ncrate-type = [\"rlib\", \"cdylib\"]\n");
    let (a, b) = checkouts(&[("bar/Cargo.toml", &manifest)]);
    shared(&a, "build").run();
    shared(&b, "build").run();
    // 库在 b 自己编；它的 rlib 和 a 编的一样，程序照样从 a 恢复
    assert_eq!(report(&b), (1, 1));
    assert_eq!(run(&b, "debug"), "hello\n");
}

#[cargo_test]
fn inputs_outside_the_package_are_verified() {
    let (a, b) = checkouts(&[
        (
            "bar/src/lib.rs",
            r#"pub fn greet() -> &'static str { include_str!("../../shared.txt") }"#,
        ),
        ("shared.txt", "one"),
    ]);
    // 第一次见到 shared.txt：编译前没记下，它的变更时间早于编译开始，照样入库
    wait_past_stamp_slack();
    shared(&a, "build").run();
    assert_eq!(report(&a), (0, 2));
    shared(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    assert_eq!(run(&b, "debug"), "one\n");

    a.change_file("shared.txt", "two");
    shared(&a, "build").run();
    assert_eq!(run(&a, "debug"), "two\n");
    a.change_file("shared.txt", "one");
    shared(&a, "build").run();
    assert_eq!(report(&a), (2, 0));
    assert_eq!(run(&a, "debug"), "one\n");
}

#[cargo_test]
fn inputs_seen_first_and_changed_just_before_are_not_stored() {
    let (a, b) = checkouts(&[
        (
            "bar/src/lib.rs",
            r#"pub fn greet() -> &'static str { include_str!("../../shared.txt") }"#,
        ),
        // 编库之前刚重写过 shared.txt（内容没变）
        (
            "bar/build.rs",
            r#"fn main() { std::fs::write("../shared.txt", "one").unwrap(); }"#,
        ),
        ("shared.txt", "one"),
    ]);
    wait_past_stamp_slack();
    shared(&a, "build").run();
    let why = not_stored(&a);
    assert!(
        why.contains("inputs changed while compiling or just before"),
        "{why}"
    );
    // 下一个副本编库前就记下了 shared.txt：照常核对、入库
    shared(&b, "build").run();
    assert_eq!(not_stored(&b), "{}");
    assert_eq!(run(&b, "debug"), "one\n");
}

#[cargo_test]
fn build_script_outputs() {
    let (a, b) = checkouts(&[
        (
            "bar/build.rs",
            r##"
            fn main() {
                let out = std::env::var("OUT_DIR").unwrap();
                std::fs::write(format!("{out}/greet.rs"), r#"pub fn greet() -> &'static str { "generated" }"#).unwrap();
            }
            "##,
        ),
        (
            "bar/src/lib.rs",
            r#"include!(concat!(env!("OUT_DIR"), "/greet.rs"));"#,
        ),
    ]);
    shared(&a, "build").run();
    shared(&b, "build").run();
    // 构建脚本程序、库和主程序；构建脚本在每个副本里照常运行
    assert_eq!(report(&b), (3, 0));
    assert_eq!(run(&b, "debug"), "generated\n");
}

/// A build script of `bar` generating code from `bar/input.txt`, which it
/// declares, and the store configured to share its runs.
fn script_checkouts(script: &str) -> (Project, Project) {
    let files = [
        ("bar/build.rs", script),
        ("bar/input.txt", "generated"),
        (
            "bar/src/lib.rs",
            r#"include!(concat!(env!("OUT_DIR"), "/greet.rs"));"#,
        ),
    ];
    let (a, b) = checkouts(&files);
    fs::write(
        paths::root().join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nbuild-scripts = [\"bar\"]\n",
    )
    .unwrap();
    (a, b)
}

const DECLARING_SCRIPT: &str = r##"
    fn main() {
        println!("cargo::rerun-if-changed=input.txt");
        let text = std::fs::read_to_string("input.txt").unwrap();
        let out = std::env::var("OUT_DIR").unwrap();
        std::fs::create_dir_all(format!("{out}/sub")).unwrap();
        std::fs::write(format!("{out}/sub/data.txt"), &text).unwrap();
        std::fs::write(
            format!("{out}/greet.rs"),
            format!("pub fn greet() -> &'static str {{ {:?} }}", text.trim()),
        )
        .unwrap();
        println!("cargo::warning=ran in {}", std::env::var("CARGO_MANIFEST_DIR").unwrap());
    }
"##;

#[cargo_test]
fn build_script_runs_are_shared() {
    let (a, b) = script_checkouts(DECLARING_SCRIPT);
    shared(&a, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    // 构建脚本程序、它的运行、库和主程序都从库里来；警告照样打出，路径是 b 的
    shared(&b, "build -v")
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .with_stderr_contains("[WARNING] bar@0.1.0: ran in [..]b/foo/bar")
        .run();
    assert_eq!(report(&b), (4, 0));
    assert_eq!(run(&b, "debug"), "generated\n");

    // 改了声明的输入：重跑，入库；改回来：恢复
    b.change_file("bar/input.txt", "edited");
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "edited\n");
    b.change_file("bar/input.txt", "generated");
    shared(&b, "build -v")
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "generated\n");

    // 清空共享库：恢复来的运行要重跑
    let root = paths::root();
    fs::rename(root.join("store"), root.join("store-cleared")).unwrap();
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "generated\n");
}

/// Puts `program` in the new directory `dir`, and it first in `PATH`.
#[cfg(unix)]
fn first_in_path(dir: &str, program: &str, text: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let dir = paths::root().join(dir);
    fs::create_dir_all(&dir).unwrap();
    let program = dir.join(program);
    fs::write(&program, text).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap())
}

/// Directories put in `PATH` do not matter, unless they hold a program that
/// linking or build scripts commonly run.
#[cfg(unix)]
#[cargo_test]
fn build_script_runs_are_shared_whatever_else_path_holds() {
    let (a, b) = script_checkouts(DECLARING_SCRIPT);
    let helper = "#!/bin/sh\n";
    shared(&a, "build -v")
        .env("PATH", first_in_path("session-1", "helper", helper))
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    shared(&b, "build -v")
        .env("PATH", first_in_path("session-2", "helper", helper))
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .run();
    // 构建脚本程序和主程序是链接出来的，也从库里来
    assert_eq!(report(&b), (4, 0));

    // 换了一个 make：构建脚本可能用到它，重跑
    fs::remove_dir_all(b.root().join("target")).unwrap();
    shared(&b, "build -v")
        .env("PATH", first_in_path("session-3", "make", helper))
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
}

/// A linker given by name is the one `PATH` finds.
#[cfg(unix)]
#[cargo_test]
fn linkers_given_by_name_are_told_apart() {
    let (a, b) = checkouts(&[]);
    fs::write(
        paths::root().join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\n[target.'cfg(unix)']\nlinker = \"my-cc\"\n",
    )
    .unwrap();
    let linker = "#!/bin/sh\nexec cc \"$@\"\n";
    let path = first_in_path("tools", "my-cc", linker);
    shared(&a, "build").env("PATH", &path).run();
    shared(&b, "build").env("PATH", &path).run();
    assert_eq!(report(&b), (2, 0));

    // 换了链接器，要链接的重来，库照样共用
    fs::remove_dir_all(b.root().join("target")).unwrap();
    let other = first_in_path("other-tools", "my-cc", linker);
    shared(&b, "build").env("PATH", &other).run();
    assert_eq!(report(&b), (1, 1));
}

/// Two checkouts of `foo`, depending on the registry package `baz` whose
/// build script is `script`, and `[crateshare]` set to `config`.
fn registry_checkouts(script: &str, config: &str) -> (Project, Project) {
    Package::new("baz", "1.0.0")
        .file("build.rs", script)
        .file(
            "src/lib.rs",
            r#"include!(concat!(env!("OUT_DIR"), "/n.rs"));"#,
        )
        .publish();
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        format!("[crateshare]\nstore = \"store\"\n{config}"),
    )
    .unwrap();
    let make = |dir: &str| {
        project_in(dir)
            .file(
                "Cargo.toml",
                r#"
                    [package]
                    name = "foo"
                    version = "0.1.0"
                    edition = "2021"

                    [dependencies]
                    baz = "1.0"
                "#,
            )
            .file("src/main.rs", r#"fn main() { println!("{}", baz::N); }"#)
            .build()
    };
    (make("a"), make("b"))
}

const WRITES_N: &str = r#"
    fn main() {
        let out = std::env::var("OUT_DIR").unwrap();
        std::fs::write(format!("{out}/n.rs"), "pub const N: u32 = 7;").unwrap();
    }
"#;

#[cargo_test]
fn build_script_runs_of_registry_packages_are_shared() {
    // 注册表包不会变：脚本什么都没声明时，整个包就是它的输入；不用列进白名单
    let (a, b) = registry_checkouts(WRITES_N, "");
    shared(&a, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    shared(&b, "build -v")
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "7\n");
}

#[cargo_test]
fn build_script_runs_can_be_kept_unshared() {
    let (a, b) = registry_checkouts(WRITES_N, "unshared-build-scripts = [\"baz\"]\n");
    shared(&a, "build -v").run();
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    let why = fs::read_to_string(b.root().join("target/crateshare/last-build.json")).unwrap();
    assert!(why.contains("unshared-build-scripts"), "{why}");
}

#[cargo_test]
fn build_script_runs_naming_paths_now_gone_run_again() {
    // 脚本探到的系统库目录后来没了（系统库升级）：不恢复，重跑再探
    let lib = paths::root().join("system-lib");
    fs::create_dir_all(&lib).unwrap();
    let script = format!(
        r#"
        fn main() {{
            let out = std::env::var("OUT_DIR").unwrap();
            std::fs::write(format!("{{out}}/n.rs"), "pub const N: u32 = 7;").unwrap();
            println!("cargo::rustc-link-search=native={{}}", {:?});
        }}
        "#,
        lib.display().to_string()
    );
    let (a, b) = registry_checkouts(&script, "");
    shared(&a, "build -v").run();
    fs::remove_dir(&lib).unwrap();
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    let why = fs::read_to_string(b.root().join("target/crateshare/last-build.json")).unwrap();
    assert!(why.contains("system-lib"), "{why}");
}

/// A build script compiling a C file it writes into `OUT_DIR` with the
/// flags `cc` would read, as some `-sys` crates do; the object names the
/// file by its path in `OUT_DIR`, in this checkout.
#[cfg(unix)]
const COMPILES_C: &str = r#"
    fn main() {
        let out = std::env::var("OUT_DIR").unwrap();
        let target = std::env::var("TARGET").unwrap().replace('-', "_");
        let flags = std::env::var(format!("CFLAGS_{target}")).unwrap_or_default();
        if std::env::var("BAZ_REJECT_MAP").is_ok() && flags.contains("file-prefix-map") {
            // 失败前写一半、报个错：重跑时这些都不能留下
            std::fs::write(format!("{out}/partial"), "").unwrap();
            println!("cargo::error=rejected the prefix map");
            std::process::exit(1);
        }
        assert!(!std::path::Path::new(&format!("{out}/partial")).exists());
        let c = format!("{out}/x.c");
        std::fs::write(&c, "const char *where(void) { return __FILE__; }\n").unwrap();
        let ok = std::process::Command::new("cc")
            .args(flags.split_whitespace())
            .args(["-g", "-c", &c, "-o", &format!("{out}/x.o")])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        std::fs::write(format!("{out}/n.rs"), "pub const N: u32 = 7;").unwrap();
    }
"#;

#[cfg(unix)]
#[cargo_test]
fn objects_compiled_in_out_dir_do_not_name_the_checkout() {
    let (a, b) = registry_checkouts(COMPILES_C, "");
    shared(&a, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    let (_, published) = report(&a);
    assert!(published >= 3, "{published}");
    shared(&b, "build -v")
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "7\n");
}

#[cfg(unix)]
#[cargo_test]
fn build_scripts_failing_with_the_prefix_map_run_again_without() {
    let (a, b) = registry_checkouts(COMPILES_C, "");
    shared(&a, "build -v").env("BAZ_REJECT_MAP", "1").run();
    // 不带映射重跑成功了，但这次运行不入库
    let text = fs::read_to_string(a.root().join("target/crateshare/last-build.json")).unwrap();
    assert!(text.contains("failed with the file prefix map"), "{text}");
    shared(&b, "build -v")
        .env("BAZ_REJECT_MAP", "1")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "7\n");
}

#[cargo_test]
fn build_script_runs_verify_declared_directories() {
    let (a, b) = script_checkouts(
        r##"
        fn main() {
            println!("cargo::rerun-if-changed=data");
            let text = std::fs::read_to_string("data/greeting.txt").unwrap();
            let out = std::env::var("OUT_DIR").unwrap();
            std::fs::write(
                format!("{out}/greet.rs"),
                format!("pub fn greet() -> &'static str {{ {:?} }}", text.trim()),
            )
            .unwrap();
        }
        "##,
    );
    for p in [&a, &b] {
        fs::create_dir_all(p.root().join("bar/data")).unwrap();
        fs::write(p.root().join("bar/data/greeting.txt"), "generated").unwrap();
    }
    // 第一次运行时目录还没记录过：它和里面的文件都早于运行开始，照样入库
    wait_past_stamp_slack();
    shared(&a, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    shared(&b, "build -v")
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "generated\n");
    // 目录里的文件改了内容、名字没变：也要重跑
    b.change_file("bar/data/greeting.txt", "edited");
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "edited\n");
}

#[cargo_test]
fn build_script_runs_changing_their_inputs_are_not_stored() {
    let (a, b) = script_checkouts(
        r##"
        fn main() {
            println!("cargo::rerun-if-changed=../extra/greeting.txt");
            let text = std::fs::read_to_string("../extra/greeting.txt").unwrap();
            // 运行中重写了自己声明的输入，内容没变
            std::fs::write("../extra/greeting.txt", &text).unwrap();
            let out = std::env::var("OUT_DIR").unwrap();
            std::fs::write(
                format!("{out}/greet.rs"),
                format!("pub fn greet() -> &'static str {{ {:?} }}", text.trim()),
            )
            .unwrap();
        }
        "##,
    );
    for p in [&a, &b] {
        fs::create_dir_all(p.root().join("extra")).unwrap();
        fs::write(p.root().join("extra/greeting.txt"), "generated").unwrap();
    }
    wait_past_stamp_slack();
    shared(&a, "build").run();
    let why = not_stored(&a);
    assert!(
        why.contains("inputs changed while running or just before"),
        "{why}"
    );
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "generated\n");
}

#[cargo_test]
fn build_script_runs_check_the_files_of_the_package() {
    // 什么都没声明：和 Cargo 一样看整个包，包括包里有哪些文件
    let (a, b) = script_checkouts(
        r##"
        fn main() {
            let text = if std::path::Path::new("extra.txt").exists() { "extra" } else { "plain" };
            let out = std::env::var("OUT_DIR").unwrap();
            std::fs::write(
                format!("{out}/greet.rs"),
                format!("pub fn greet() -> &'static str {{ {text:?} }}"),
            )
            .unwrap();
        }
        "##,
    );
    shared(&a, "build").run();
    shared(&b, "build -v")
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "plain\n");
    // 多了一个文件，别的文件都没变：不能恢复 a 的运行
    b.change_file("bar/extra.txt", "");
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "extra\n");
}

/// Where the build script programs of `a` and `b` differ, byte by byte: the
/// same program linked in two checkouts should differ only where the run
/// keys leave it out.
fn programs_differ(a: &Project, b: &Project) -> String {
    let programs = |p: &Project| {
        let mut found = Vec::new();
        let mut stack = vec![p.root().join("target")];
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                if path.is_dir() {
                    stack.push(path);
                } else if name.starts_with("build_script_build")
                    && matches!(
                        path.extension().and_then(|x| x.to_str()),
                        None | Some("exe")
                    )
                {
                    let rel = path.strip_prefix(p.root()).unwrap().to_path_buf();
                    found.push((rel, fs::read(&path).unwrap()));
                }
            }
        }
        found.sort();
        found
    };
    let mut out = String::new();
    for ((rel, x), (_, y)) in programs(a).into_iter().zip(programs(b)) {
        let at: Vec<String> = (0..x.len().max(y.len()))
            .filter(|&i| x.get(i) != y.get(i))
            .take(24)
            .map(|i| format!("{i:#x}"))
            .collect();
        out += &format!(
            "{}: {} / {} bytes, differ at {at:?}\n",
            rel.display(),
            x.len(),
            y.len()
        );
    }
    out
}

#[cargo_test]
fn build_script_runs_restore_the_whole_out_dir() {
    let (a, b) = script_checkouts(
        r##"
        fn main() {
            println!("cargo::rerun-if-changed=input.txt");
            let text = std::fs::read_to_string("input.txt").unwrap();
            let out = std::env::var("OUT_DIR").unwrap();
            std::fs::write(format!("{out}/{}.marker", text.trim()), "").unwrap();
            std::fs::write(
                format!("{out}/greet.rs"),
                format!("pub fn greet() -> &'static str {{ {:?} }}", text.trim()),
            )
            .unwrap();
        }
        "##,
    );
    shared(&a, "build").run();
    // b 先跑出自己的文件，再改回和 a 一样：恢复后 OUT_DIR 里不能留着 b 的旧文件
    b.change_file("bar/input.txt", "edited");
    shared(&b, "build").run();
    b.change_file("bar/input.txt", "generated");
    // 带上恢复过程的日志：没恢复时连同记下的原因一起打出来
    let out = shared(&b, "build -v")
        .env("CARGO_LOG", "cargo::compiler::rust_share=debug")
        .exec_with_output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let why = fs::read_to_string(b.root().join("target/crateshare/last-build.json")).unwrap();
    assert!(
        !stderr
            .lines()
            .any(|l| l.trim_start().starts_with("Running `") && l.contains("build_script_build")),
        "{stderr}\n{why}\n{}",
        programs_differ(&a, &b)
    );
    assert_eq!(run(&b, "debug"), "generated\n");
    let mut markers = Vec::new();
    let mut stack = vec![b.root().join("target")];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else if e.path().extension().is_some_and(|x| x == "marker") {
                markers.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    assert_eq!(markers, ["generated.marker"]);
}

#[cargo_test]
fn build_script_runs_can_name_the_version_reviewed() {
    let (a, b) = script_checkouts(DECLARING_SCRIPT);
    let config = paths::root().join(".cargo/config.toml");
    fs::write(
        &config,
        "[crateshare]\nstore = \"store\"\nbuild-scripts = [\"bar@0.2.0\"]\n",
    )
    .unwrap();
    shared(&a, "build").run();
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    fs::write(
        &config,
        "[crateshare]\nstore = \"store\"\nbuild-scripts = [\"bar@0.1.0\"]\n",
    )
    .unwrap();
    a.change_file("bar/input.txt", "generated");
    shared(&a, "build").run();
    b.change_file("bar/input.txt", "generated");
    shared(&b, "build -v")
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .run();
}

#[cargo_test]
fn build_script_runs_naming_paths_outside_out_dir_are_not_shared() {
    let external = paths::root().join("external");
    fs::create_dir_all(&external).unwrap();
    fs::write(external.join("greeting.txt"), "generated").unwrap();
    let (a, b) = script_checkouts(&format!(
        r##"
        fn main() {{
            let out = std::env::var("OUT_DIR").unwrap();
            println!("cargo::rustc-env=EXTERNAL={{}}", {:?});
            std::fs::write(
                format!("{{out}}/greet.rs"),
                "pub fn greet() -> &'static str {{ include_str!(concat!(env!(\"EXTERNAL\"), \"/greeting.txt\")) }}",
            )
            .unwrap();
        }}
        "##,
        external.display().to_string()
    ));
    shared(&a, "build").run();
    let text = fs::read_to_string(a.root().join("target/crateshare/last-build.json")).unwrap();
    assert!(
        text.contains("an output names a path outside OUT_DIR"),
        "{text}"
    );
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(run(&b, "debug"), "generated\n");
}

#[cargo_test]
fn build_script_runs_need_review() {
    // 没列进 `build-scripts` 的包，构建脚本在每个副本里照常运行
    let (a, b) = checkouts(&[
        ("bar/build.rs", DECLARING_SCRIPT),
        ("bar/input.txt", "generated"),
        (
            "bar/src/lib.rs",
            r#"include!(concat!(env!("OUT_DIR"), "/greet.rs"));"#,
        ),
    ]);
    shared(&a, "build").run();
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    assert_eq!(report(&b), (3, 0));
}

#[cargo_test]
fn build_script_runs_naming_the_checkout_are_not_shared() {
    let (a, b) = script_checkouts(
        r##"
        fn main() {
            let out = std::env::var("OUT_DIR").unwrap();
            let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            std::fs::write(
                format!("{out}/greet.rs"),
                format!("pub fn greet() -> &'static str {{ {dir:?} }}"),
            )
            .unwrap();
        }
        "##,
    );
    shared(&a, "build").run();
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    let out = run(&b, "debug").replace('\\', "/");
    assert!(out.ends_with("b/foo/bar\n"), "{out}");
}

#[cargo_test]
fn restore_logs_read_in_part_are_merged_once() {
    let (a, _b) = checkouts(&[]);
    shared(&a, "build").run();
    let log = a.root().join("target/crateshare/units-999.log");
    fs::write(&log, "{bad}\n").unwrap();
    shared(&a, "build")
        .with_stderr_contains(
            "[WARNING] crateshare: cannot read all of the restore log `[..]units-999.log`[..]",
        )
        .run();
    assert!(!log.exists());
    assert!(
        a.root()
            .join("target/crateshare/units-999.log.unreadable")
            .exists()
    );
    // 改名留存的日志不再合并，也不再提示
    shared(&a, "build")
        .with_stderr_does_not_contain("[..]restore log[..]")
        .run();
}

#[cargo_test]
fn private_profiles_are_not_shared() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build --profile dist").run();
    shared(&b, "build --profile dist").run();
    assert_eq!(report(&b), (0, 0));
    assert_eq!(run(&b, "dist"), "hello\n");
}

#[cargo_test]
fn clean_keeps_the_store() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    shared(&a, "clean")
        .with_stderr_contains(
            "[NOTE] units shared with other checkouts were kept in `[..]store`[..]",
        )
        .run();
    shared(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
}

#[cargo_test]
fn off_in_cargo_tests() {
    let (a, b) = checkouts(&[]);
    a.cargo("build").run();
    b.cargo("build").run();
    assert!(!b.root().join("target/crateshare").exists());
    assert!(!paths::root().join("store").exists());
}

#[cargo_test]
fn opt_out() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    let mut e = b.cargo("build");
    e.env("CRATESHARE", "0").run();
    assert!(!b.root().join("target/crateshare").exists());
    assert_eq!(run(&b, "debug"), "hello\n");
}

/// Installs a `cargo-crateshare` tool that only logs how it is run.
#[cfg(unix)]
fn logging_tool() -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let log = paths::root().join("tool.log");
    let tool = paths::cargo_home().join("bin/cargo-crateshare");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::write(
        &tool,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    log
}

/// The registrations of the build directories using the store in `root`.
fn registrations(root: &Path) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for store in fs::read_dir(root.join("store")).unwrap().flatten() {
        let Ok(files) = fs::read_dir(store.path().join("checkouts")) else {
            continue;
        };
        for f in files.flatten() {
            out.push(serde_json::from_slice(&fs::read(f.path()).unwrap()).unwrap());
        }
    }
    out
}

#[cfg(unix)]
#[cargo_test]
fn versions_edits_went_through_are_cleaned_after_the_build() {
    let (a, _b) = checkouts(&[]);
    fs::write(
        paths::root().join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nkeep-for-undo = true\n",
    )
    .unwrap();
    let log = logging_tool();
    shared(&a, "build").run();
    a.change_file("bar/src/lib.rs", &BAR.replace("hello", "hello 1"));
    shared(&a, "build").run();
    a.change_file("bar/src/lib.rs", &BAR.replace("hello", "hello 2"));
    shared(&a, "build").run();
    // 改了两次：原来的版本是这一轮的起点，第一次改的是上一代，都留着撤销用，不清
    assert!(
        !fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("--after-build")
    );
    a.change_file("bar/src/lib.rs", &BAR.replace("hello", "hello 3"));
    shared(&a, "build").run();
    // 第三次改：第一次改的版本换下了，记下来并在构建后起一次只清库的 gc
    let reg = registrations(&paths::root());
    assert_eq!(reg.len(), 1);
    let replaced = reg[0]["replaced"].as_object().unwrap();
    assert_eq!(replaced.len(), 2);
    // 工具在后台起，日志稍后才写
    let started = std::time::Instant::now();
    while !fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("gc --auto --after-build --store")
    {
        assert!(
            started.elapsed().as_secs() < 30,
            "no gc started after the build"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        fs::read_dir(paths::root().join("store"))
            .unwrap()
            .flatten()
            .any(|s| s.path().join("gc-again").exists())
    );
    // 改回第一次的内容：恢复出来的条目不再算换下的
    a.change_file("bar/src/lib.rs", &BAR.replace("hello", "hello 1"));
    shared(&a, "build").run();
    let reg = registrations(&paths::root());
    let replaced = reg[0]["replaced"].as_object().unwrap();
    assert!(
        replaced
            .keys()
            .all(|e| !reg[0]["entries"].as_array().unwrap().iter().any(|u| u == e))
    );
}

#[cfg(unix)]
#[cargo_test]
fn by_default_what_an_edit_replaced_goes_after_the_build() {
    let (a, _b) = checkouts(&[]);
    let log = logging_tool();
    shared(&a, "build").run();
    a.change_file("bar/src/lib.rs", &BAR.replace("hello", "hello 1"));
    shared(&a, "build").run();
    // 不为撤销留：改一次，原来的版本就换下了，构建后起一次只清库的 gc
    let reg = registrations(&paths::root());
    assert!(reg[0]["previous"].as_array().unwrap().is_empty());
    assert!(reg[0]["base"].as_array().unwrap().is_empty());
    assert_eq!(reg[0]["replaced"].as_object().unwrap().len(), 2);
    let started = std::time::Instant::now();
    while !fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("gc --auto --after-build --store")
    {
        assert!(
            started.elapsed().as_secs() < 30,
            "no gc started after the build"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // 接着又改：刚清过，这次不再起，只把请求留给之后的构建
    let store = fs::read_dir(paths::root().join("store"))
        .unwrap()
        .flatten()
        .map(|s| s.path())
        .find(|s| s.join("gc-after-stamp").exists())
        .unwrap();
    let cleanings = || {
        fs::read_to_string(&log)
            .unwrap()
            .matches("--after-build")
            .count()
    };
    let before = cleanings();
    fs::remove_file(store.join("gc-again")).unwrap();
    a.change_file("bar/src/lib.rs", &BAR.replace("hello", "hello 2"));
    shared(&a, "build").run();
    assert!(store.join("gc-again").exists());
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(cleanings(), before);
    // 隔够了时间，没改动到条目的构建也把留下的请求做掉
    let stamp = fs::File::options()
        .write(true)
        .open(store.join("gc-after-stamp"))
        .unwrap();
    stamp
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(600))
        .unwrap();
    a.change_file("bar/src/lib.rs", &BAR.replace("hello", "hello 3"));
    shared(&a, "build").run();
    let started = std::time::Instant::now();
    while cleanings() == before {
        assert!(started.elapsed().as_secs() < 30, "no gc started later");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[cargo_test]
fn restored_incremental_units_are_warmed() {
    let (a, b) = checkouts(&[]);
    // 显式关闭共享增量，验证退回私有增量缓存时的后台预热（warm）路径
    fs::write(
        paths::root().join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = false\n",
    )
    .unwrap();
    let log = logging_tool();
    // 测试环境默认关增量编译
    let incremental = |p: &Project, args: &str| {
        let mut e = shared(p, args);
        e.env("CARGO_INCREMENTAL", "1");
        e
    };
    incremental(&a, "build").run();
    incremental(&b, "build").run();
    assert_eq!(report(&b), (2, 0));

    // 两个都是本地包、增量编译：都列出来，构建结束后启动预热
    let warm = b.root().join("target/crateshare/warm");
    let listed: Vec<_> = fs::read_dir(&warm).unwrap().flatten().collect();
    assert_eq!(listed.len(), 2);
    let (mut names, mut outputs) = (Vec::new(), Vec::new());
    for file in &listed {
        let unit: serde_json::Value =
            serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
        let args: Vec<&str> = unit["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert!(args.contains(&"--out-dir"));
        assert!(args.iter().any(|a| a.starts_with("incremental=")));
        let at = args.iter().position(|a| *a == "--crate-name").unwrap();
        names.push(args[at + 1].to_owned());
        for output in unit["outputs"].as_array().unwrap() {
            outputs.push(output[0].as_str().unwrap().to_owned());
        }
        assert!(!unit["outputs"].as_array().unwrap().is_empty());
        assert!(
            unit["lock"]
                .as_str()
                .unwrap()
                .ends_with(".cargo-build-lock")
        );
    }
    let started = format!("warm {}", b.root().join("target").display());
    let mut text = String::new();
    for _ in 0..100 {
        text = fs::read_to_string(&log).unwrap_or_default();
        if text.contains(&started) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(text.contains(&started), "{text}");

    // 副本里已经有这个 crate 的增量缓存时（撤销、切分支后恢复的）不列出
    let incremental_dir = b.root().join("target/debug/incremental");
    for name in &names {
        fs::create_dir_all(incremental_dir.join(format!("{name}-0test/s-0test"))).unwrap();
    }
    fs::remove_dir_all(&warm).unwrap();
    for output in &outputs {
        fs::remove_file(output).unwrap();
    }
    incremental(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    assert!(fs::read_dir(&warm).map_or(true, |mut d| d.next().is_none()));

    // 不预热时不列出
    fs::write(
        paths::root().join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = false\nwarm-incremental = false\n",
    )
    .unwrap();
    incremental(&b, "clean").run();
    incremental(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    assert!(!warm.exists());
}

#[cargo_test]
fn units_are_restored_whichever_installation_of_cargo_builds() {
    // 同一个 cargo 装在两处（两个 CARGO_HOME、换过安装位置）：rustc 拿到的 CARGO 不同
    let cargo_at = |dir: &str| {
        let path = paths::root()
            .join(dir)
            .join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::hard_link(cargo_exe(), &path).unwrap();
        path
    };
    let (one, two) = (cargo_at("one"), cargo_at("two"));
    let build = |p: &Project, cargo: &Path| {
        p.process(cargo).arg("build").env("CRATESHARE", "1").run();
    };
    let (a, b) = checkouts(&[]);
    build(&a, &one);
    build(&b, &two);
    assert_eq!(report(&b), (2, 0));

    // 读了它的 crate 不恢复
    let main = r#"fn main() { println!("{}", env!("CARGO")); }"#;
    fs::write(a.root().join("src/main.rs"), main).unwrap();
    fs::write(b.root().join("src/main.rs"), main).unwrap();
    build(&a, &one);
    build(&b, &two);
    assert_eq!(report(&b), (0, 1));
    assert_eq!(run(&b, "debug").trim(), two.to_str().unwrap());
}

/// The finished incremental sessions under `dir`, by crate directory.
fn incremental_sessions(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for c in fs::read_dir(dir).into_iter().flatten().flatten() {
        for s in fs::read_dir(c.path()).into_iter().flatten().flatten() {
            let name = s.file_name().into_string().unwrap();
            if name.starts_with("s-") && !name.ends_with(".lock") && !name.ends_with("-working") {
                out.push(format!("{}/{name}", c.file_name().to_string_lossy()));
            }
        }
    }
    out.sort();
    out
}

#[cargo_test]
fn incremental_caches_start_from_another_checkout() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let (a, b) = (checkout("a", &[]), checkout("b", &[]));
    let incremental = |p: &Project, args: &str| {
        let mut e = shared(p, args);
        e.env("CARGO_INCREMENTAL", "1");
        e
    };
    incremental(&a, "build").run();
    assert_eq!(report(&a), (0, 2));
    incremental(&b, "build").run();
    // 两个副本直接共用库里的共享增量目录，不在各自 target 里复制多份，也不用预热
    assert_eq!(report(&b), (2, 0));
    let reg = registrations(&root);
    let starts = reg[0]["starts_at"].as_str().unwrap().to_owned();
    let store_root = fs::read_dir(root.join("store"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("checkouts").is_dir())
        .unwrap();
    let shared_inc = store_root.join(&starts).join("debug%2Fincremental");
    assert_eq!(incremental_sessions(&shared_inc).len(), 2);
    assert!(incremental_sessions(&a.root().join("target/debug/incremental")).is_empty());
    assert!(incremental_sessions(&b.root().join("target/debug/incremental")).is_empty());
    let warm = b.root().join("target/crateshare/warm");
    assert!(fs::read_dir(&warm).map_or(true, |mut d| d.next().is_none()));

    // 改了照常编，各改各的
    b.change_file(
        "src/main.rs",
        r#"fn main() { println!("{} from b", bar::greet()); }"#,
    );
    incremental(&b, "build").run();
    assert_eq!(run(&b, "debug"), "hello from b\n");
    assert_eq!(run(&a, "debug"), "hello\n");
}

#[cargo_test]
fn incremental_caches_are_shared_by_a_workspace_beside_path_packages() {
    // 工作区在 app/，路径依赖在旁边的 engine/：副本根是上一级，工作区里的 crate 照样共用增量缓存
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let make = |dir: &str| {
        project_in(dir)
            .file("app/Cargo.toml", "[workspace]\nmembers = [\"main\"]\n")
            .file(
                "app/main/Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                engine = { path = "../../engine" }
                "#,
            )
            .file(
                "app/main/src/main.rs",
                r#"fn main() { println!("{}", engine::show(engine::name())); }"#,
            )
            .file(
                "engine/Cargo.toml",
                &format!("[workspace]\n{}", BAR_MANIFEST.replace("bar", "engine")),
            )
            .file(
                "engine/src/lib.rs",
                r#"
                pub fn name() -> &'static str { "engine" }
                pub fn show<T: std::fmt::Display>(t: T) -> String { format!("{t}") }
                "#,
            )
            .build()
    };
    let (a, b) = (make("a"), make("b"));
    let build = |p: &Project| {
        let mut e = p.cargo("build");
        e.cwd(p.root().join("app"))
            .env("CRATESHARE", "1")
            .env("CARGO_INCREMENTAL", "1");
        e
    };
    let app_report = |p: &Project| {
        let text =
            fs::read_to_string(p.root().join("app/target/crateshare/last-build.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        (
            v["restored"].as_u64().unwrap(),
            v["published"].as_u64().unwrap(),
        )
    };
    let run_app = |p: &Project| {
        let out = std::process::Command::new(p.root().join("app/target/debug/app"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    build(&a).run();
    assert_eq!(app_report(&a), (0, 2));
    build(&b).run();
    assert_eq!(app_report(&b), (2, 0));
    assert_eq!(run_app(&b), "engine\n");

    let reg = registrations(&root);
    let starts = reg[0]["starts_at"].as_str().unwrap().to_owned();
    let store_root = fs::read_dir(root.join("store"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("checkouts").is_dir())
        .unwrap();
    let shared_inc = store_root.join(&starts).join("debug%2Fincremental");
    let app_sessions = |dir: &Path| {
        incremental_sessions(dir)
            .into_iter()
            .filter(|s| s.starts_with("app-"))
            .count()
    };
    assert_eq!(app_sessions(&shared_inc), 1);
    assert_eq!(
        app_sessions(&a.root().join("app/target/debug/incremental")),
        0
    );
    assert_eq!(
        app_sessions(&b.root().join("app/target/debug/incremental")),
        0
    );

    // 在 b 里改了照常编，a 不受影响
    b.change_file(
        "app/main/src/main.rs",
        r#"fn main() { println!("{} from b", engine::show(engine::name())); }"#,
    );
    build(&b).run();
    assert_eq!(run_app(&b), "engine from b\n");
    assert_eq!(run_app(&a), "engine\n");
}

#[cargo_test]
fn incremental_caches_start_from_those_kept_in_the_store() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let (a, b) = (checkout("a", &[]), checkout("b", &[]));
    shared(&a, "build").env("CARGO_INCREMENTAL", "1").run();
    let reg = registrations(&root);
    let starts = reg[0]["starts_at"].as_str().unwrap().to_owned();
    let store_root = fs::read_dir(root.join("store"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("checkouts").is_dir())
        .unwrap();
    let shared_inc = store_root.join(&starts).join("debug%2Fincremental");
    assert_eq!(incremental_sessions(&shared_inc).len(), 2);
    // 删掉 a 的整个构建目录后，共享增量缓存仍在库里，b 照常复用
    fs::rename(a.root().join("target"), a.root().join("target-gone")).unwrap();
    shared(&b, "build").env("CARGO_INCREMENTAL", "1").run();
    assert_eq!(report(&b), (2, 0));
    assert_eq!(incremental_sessions(&shared_inc).len(), 2);
}

#[cargo_test]
fn corrupted_shared_incremental_cache_heals_automatically() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let a = checkout("a", &[]);
    shared(&a, "build").env("CARGO_INCREMENTAL", "1").run();
    let reg = registrations(&root);
    let starts = reg[0]["starts_at"].as_str().unwrap().to_owned();
    let store_root = fs::read_dir(root.join("store"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("checkouts").is_dir())
        .unwrap();
    let shared_inc = store_root.join(&starts).join("debug%2Fincremental");
    // 故意写坏共享增量目录里所有会话的 dep-graph.bin
    let mut corrupted = 0;
    for c in fs::read_dir(&shared_inc).unwrap().flatten() {
        for s in fs::read_dir(c.path()).unwrap().flatten() {
            let dg = s.path().join("dep-graph.bin");
            if dg.is_file() {
                fs::write(&dg, b"corrupted-incremental-graph-bytes").unwrap();
                corrupted += 1;
            }
        }
    }
    assert!(corrupted >= 2);
    a.change_file("bar/src/lib.rs", &BAR.replace("hello", "healed"));
    shared(&a, "build").env("CARGO_INCREMENTAL", "1").run();
    assert_eq!(run(&a, "debug"), "healed\n");
}

#[cargo_test]
fn fast_dev_enables_no_embed_metadata_parallel_frontend_and_lean_dev() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nfast-dev = true\n",
    )
    .unwrap();
    let (a, b) = (checkout("a", &[]), checkout("b", &[]));
    let mut cmd_a = shared(&a, "build -v");
    cmd_a
        .env("CARGO_INCREMENTAL", "1")
        .with_stderr_contains("[..]-Z embed-metadata=no[..]")
        .with_stderr_contains("[..]-C debuginfo=line-tables-only[..]")
        .with_stderr_does_not_contain("[..]-Zthreads=[..]");
    #[cfg(unix)]
    cmd_a.with_stderr_contains("[..]-Zremap-cwd-prefix=.[..]");
    cmd_a.run();
    assert_eq!(report(&a), (0, 2));
    // 第二个副本照常 100% 恢复（同时恢复 .rlib 与 .rmeta）
    shared(&b, "build").env("CARGO_INCREMENTAL", "1").run();
    assert_eq!(report(&b), (2, 0));
    assert_eq!(run(&b, "debug"), "hello\n");

    // 显式开启 parallel-frontend 时注入 -Zthreads=N
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nfast-dev = true\nparallel-frontend = 2\n",
    )
    .unwrap();
    let c = checkout("c", &[]);
    shared(&c, "build -v")
        .env("CARGO_INCREMENTAL", "1")
        .with_stderr_contains("[..]-Zthreads=2[..]")
        .run();

    // 稳定版上即使开了 fast-dev，crate 仍然不能开任何不稳定特性门（用 1.100 仍存在的 portable_simd）
    let version = std::process::Command::new("rustc")
        .arg("-vV")
        .output()
        .unwrap();
    let release = String::from_utf8_lossy(&version.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("release: ").map(str::to_owned))
        .unwrap();
    if !release.contains("-nightly") && !release.contains("-dev") {
        b.change_file(
            "bar/src/lib.rs",
            "#![feature(portable_simd)]\npub fn greet() -> &'static str { \"x\" }\n",
        );
        shared(&b, "build")
            .env("CARGO_INCREMENTAL", "1")
            .with_status(101)
            .with_stderr_contains("[..]E0725[..]")
            .run();
    }
}

#[cargo_test]
fn no_embed_metadata_respects_env_bootstrap_user_z_flags_and_dist_profile() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();

    // 1. [env] 中显式设置 RUSTC_BOOTSTRAP = "-1" 时，绝不覆盖它且不注入 -Z embed-metadata=no
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nfast-dev = true\n\n[env]\nRUSTC_BOOTSTRAP = \"-1\"\n",
    )
    .unwrap();
    let a = checkout("a", &[]);
    shared(&a, "build -v")
        .with_stderr_does_not_contain("[..]-Z embed-metadata=no[..]")
        .with_stderr_does_not_contain("[..]-Zremap-cwd-prefix=.[..]")
        .run();

    // 2. fast-dev 在 dist（私有发布档）和 release 下不注入 -Z embed-metadata=no
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nfast-dev = true\n",
    )
    .unwrap();
    let b = checkout("b", &[]);
    shared(&b, "build -v --profile dist")
        .with_stderr_does_not_contain("[..]-Z embed-metadata=no[..]")
        .run();
    shared(&b, "build -v --release")
        .with_stderr_does_not_contain("[..]-Z embed-metadata=no[..]")
        .run();

    // 2b. private-profiles = ["test"] 必须按请求的 profile 名匹配（不能只看 dev/debug）
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nfast-dev = true\nprivate-profiles = [\"test\"]\n",
    )
    .unwrap();
    let d = checkout("d", &[]);
    shared(&d, "test --no-run -v")
        .with_stderr_does_not_contain("[..]-Z embed-metadata=no[..]")
        .run();

    // 3. 用户传 RUSTFLAGS 或 cargo rustc -- -Zallow-features=portable_simd / -Zembed-metadata=no 时，
    //    稳定版绝不通过 crateshare 的 RUSTC_BOOTSTRAP 放行它
    let version = std::process::Command::new("rustc")
        .arg("-vV")
        .output()
        .unwrap();
    let release = String::from_utf8_lossy(&version.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("release: ").map(str::to_owned))
        .unwrap();
    if !release.contains("-nightly") && !release.contains("-dev") {
        fs::write(
            root.join(".cargo/config.toml"),
            "[crateshare]\nstore = \"store\"\nfast-dev = true\n",
        )
        .unwrap();
        let c = checkout("c", &[]);
        shared(&c, "rustc -p bar -- -Zembed-metadata=no")
            .env("CARGO_INCREMENTAL", "1")
            .with_status(101)
            .with_stderr_contains("[..]-Z[..]")
            .run();
        c.change_file(
            "bar/src/lib.rs",
            "#![feature(portable_simd)]\npub fn greet() -> &'static str { \"x\" }\n",
        );
        shared(&c, "build")
            .env("RUSTFLAGS", "-Zallow-features=portable_simd")
            .with_status(101)
            .with_stderr_does_not_contain("[..]-Z embed-metadata=no[..]")
            .run();
        shared(&c, "rustc -p bar -- -Zallow-features=portable_simd")
            .with_status(101)
            .with_stderr_does_not_contain("[..]-Z embed-metadata=no[..]")
            .run();
    }
}

#[cfg(unix)]
#[cargo_test]
fn incremental_caches_are_not_started_elsewhere_when_rustc_bootstrap_is_set() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let (a, b) = (checkout("a", &[]), checkout("b", &[]));
    logging_tool();
    // 用户自己给了 RUSTC_BOOTSTRAP：不覆盖它，照稳定版的做法来，恢复的 crate 去预热
    let build = |p: &Project| {
        shared(p, "build")
            .env("CARGO_INCREMENTAL", "1")
            .env("RUSTC_BOOTSTRAP", "-1")
            .run();
    };
    build(&a);
    build(&b);
    assert_eq!(report(&b), (2, 0));
    assert!(incremental_sessions(&b.root().join("target/debug/incremental")).is_empty());
    let warm = b.root().join("target/crateshare/warm");
    assert_eq!(fs::read_dir(&warm).unwrap().count(), 2);
}

#[cargo_test]
fn units_compiled_with_rustc_log_are_left_out() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let (a, b, c) = (checkout("a", &[]), checkout("b", &[]), checkout("c", &[]));
    let build = |p: &Project| {
        let mut e = shared(p, "build");
        e.env("CARGO_INCREMENTAL", "1");
        e
    };
    let logged = |p: &Project| {
        build(p).env("RUSTC_LOG", "rustc_session=info").run();
        let text = fs::read_to_string(p.root().join("target/crateshare/last-build.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["not_published"]["`RUSTC_LOG` is set"], 2, "{text}");
        // 增量缓存写在自己的构建目录里
        let own = p.root().join("target/debug/incremental");
        assert_eq!(incremental_sessions(&own).len(), 2);
    };
    // 带 RUSTC_LOG 写的增量缓存，下一次不带它编时 rustc 会在结尾崩一次：这样编的单元不入库，
    // 也不写各副本共用的那份缓存
    logged(&a);
    assert_eq!(report(&a), (0, 0));
    let store_root = fs::read_dir(root.join("store"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("checkouts").is_dir())
        .unwrap();
    let shared_sessions = || -> usize {
        fs::read_dir(store_root.join("shared-incremental"))
            .into_iter()
            .flatten()
            .flatten()
            .flat_map(|rustc| fs::read_dir(rustc.path()).into_iter().flatten().flatten())
            .map(|bucket| incremental_sessions(&bucket.path()).len())
            .sum()
    };
    assert_eq!(shared_sessions(), 0);

    // 不带它的照常：自己编、入库，用共用的缓存
    build(&b).run();
    assert_eq!(report(&b), (0, 2));
    assert_eq!(shared_sessions(), 2);
    assert!(incremental_sessions(&b.root().join("target/debug/incremental")).is_empty());

    // 库里有了也不恢复：要 rustc 真的跑才有日志
    logged(&c);
    assert_eq!(report(&c), (0, 0));
    assert_eq!(shared_sessions(), 2);
    assert_eq!(run(&c, "debug"), "hello\n");
}

#[cfg(unix)]
#[cargo_test]
fn incremental_caches_are_not_started_elsewhere_with_argument_files() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    // 参数文件里的选项 cargo 看不到，可能有 -Z：不启用
    fs::write(
        root.join("flags.txt"),
        "--cfg\nfrom_a_file\n-Cmetadata=from_a_file\n",
    )
    .unwrap();
    let flags = format!("@{}", root.join("flags.txt").display());
    let (a, b) = (checkout("a", &[]), checkout("b", &[]));
    logging_tool();
    let build = |p: &Project| {
        shared(p, "build")
            .env("CARGO_INCREMENTAL", "1")
            .env("RUSTFLAGS", &flags)
            .run();
    };
    build(&a);
    build(&b);
    assert_eq!(report(&b), (2, 0));
    assert!(incremental_sessions(&b.root().join("target/debug/incremental")).is_empty());
    // 这些单元记作没从别处起步，键里带上参数文件里的 metadata：gc 不会早收它们的缓存
    let started =
        fs::read_to_string(b.root().join("target/crateshare/started-incremental")).unwrap();
    assert!(!started.is_empty(), "{started}");
    for line in started.lines() {
        assert!(
            line.ends_with("\t0") && line.contains("from_a_file"),
            "{started}"
        );
    }
}

#[cfg(unix)]
#[cargo_test]
fn caches_built_through_a_wrapper_are_kept_two_weeks() {
    use std::os::unix::fs::PermissionsExt;
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let a = checkout("a", &[]);
    // wrapper 可以改参数，编出来的是哪份缓存说不清：这个构建目录两周内哪个 crate 都不早收
    logging_tool();
    let wrapper = root.join("wrapper.sh");
    fs::write(&wrapper, "#!/bin/sh\nexec \"$@\"\n").unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    shared(&a, "build")
        .env("CARGO_INCREMENTAL", "1")
        .env("RUSTC_WRAPPER", &wrapper)
        .run();
    let started =
        fs::read_to_string(a.root().join("target/crateshare/started-incremental")).unwrap();
    let unknown: Vec<_> = started.lines().filter(|l| l.starts_with("*\t")).collect();
    assert_eq!(unknown.len(), 1, "{started}");
    assert!(unknown[0].ends_with("\t0"), "{started}");
}

#[cargo_test]
fn feature_gates_stay_closed_when_incremental_caches_are_shared() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let a = checkout(
        "a",
        &[(
            "bar/src/lib.rs",
            "#![feature(never_type)]\npub fn bar() {}\n",
        )],
    );
    // 按实际的 rustc 判断：测试开关 CARGO_TEST_DISABLE_NIGHTLY 不改变 rustc 收不收特性门
    let version = std::process::Command::new("rustc")
        .arg("-vV")
        .output()
        .unwrap();
    let release = String::from_utf8_lossy(&version.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("release: ").map(str::to_owned))
        .unwrap();
    if release.contains("-nightly") || release.contains("-dev") {
        // nightly 上不加空名单，特性门照常可用
        shared(&a, "build").env("CARGO_INCREMENTAL", "1").run();
    } else {
        shared(&a, "build")
            .env("CARGO_INCREMENTAL", "1")
            .with_status(101)
            .with_stderr_contains("[..]never_type[..]")
            .run();
    }
}

/// The object files left beside the library `bar` in `p`.
#[cfg(target_os = "macos")]
fn loose_objects(p: &Project) -> usize {
    let build = p.root().join("target/debug/build/bar");
    let mut n = 0;
    for unit in fs::read_dir(build).unwrap().flatten() {
        let Ok(out) = fs::read_dir(unit.path().join("out")) else {
            continue;
        };
        n += out
            .flatten()
            .filter(|f| f.file_name().to_string_lossy().ends_with(".rcgu.o"))
            .count();
    }
    n
}

#[cfg(target_os = "macos")]
#[cargo_test]
fn objects_left_beside_libraries_go() {
    let (a, b) = checkouts(&[]);
    // 不经共享库时 rustc 照常把目标文件留在 rlib 旁边
    a.cargo("build").env("CRATESHARE", "0").run();
    assert!(loose_objects(&a) > 0);
    shared(&b, "build").run();
    assert_eq!(loose_objects(&b), 0);
    // 程序链接的是 rlib 里的那份
    shared(&b, "run").with_stdout_data("hello\n").run();
}

/// The compilations whose object files are beside the program `foo` in
/// `p`, by the session they name.
#[cfg(target_os = "macos")]
fn object_sessions(p: &Project) -> std::collections::BTreeSet<String> {
    let mut sessions = std::collections::BTreeSet::new();
    for unit in fs::read_dir(p.root().join("target/debug/build/foo"))
        .unwrap()
        .flatten()
    {
        let Ok(out) = fs::read_dir(unit.path().join("out")) else {
            continue;
        };
        for f in out.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name.strip_suffix(".rcgu.o") {
                sessions.insert(rest.rsplit('.').next().unwrap_or("").to_owned());
            }
        }
    }
    sessions
}

#[cfg(target_os = "macos")]
#[cargo_test]
fn objects_of_earlier_compilations_of_a_program_go() {
    let (a, b) = checkouts(&[]);
    let main2 = r#"fn main() { println!("{}!", bar::greet()); }"#;
    // 增量编译时每次编译的目标文件各带自己的会话名，照常会越积越多
    let plain = |p: &Project| {
        let mut e = p.cargo("build");
        e.env("CRATESHARE", "0").env("CARGO_INCREMENTAL", "1");
        e
    };
    plain(&a).run();
    a.change_file("src/main.rs", main2);
    plain(&a).run();
    assert_eq!(object_sessions(&a).len(), 2);
    let build = |p: &Project| {
        let mut e = shared(p, "build");
        e.env("CARGO_INCREMENTAL", "1");
        e
    };
    build(&b).run();
    b.change_file("src/main.rs", main2);
    build(&b).run();
    // 只留最后一次编译的：程序的调试信息指向它们
    assert_eq!(object_sessions(&b).len(), 1);
    shared(&b, "run")
        .env("CARGO_INCREMENTAL", "1")
        .with_stdout_data("hello!\n")
        .run();
}

#[cargo_test]
fn all_keys_of_the_table_are_known() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nmax-size = \"1GB\"\nwarm-incremental = false\n\
         private-profiles = [\"dist\"]\nbuild-scripts = []\nunshared-build-scripts = []\n\
         max-unused = \"1GB\"\nshare-incremental = false\nkeep-for-undo = false\n\
         fast-dev = false\nno-embed-metadata = false\nparallel-frontend = false\n\
         lean-dev = false\ncranelift = false\ncheck-reuse-build = false\n",
    )
    .unwrap();
    let a = checkout("a", &[]);
    shared(&a, "build")
        .with_stderr_does_not_contain("[..]unused config key[..]")
        .run();
    assert_eq!(report(&a), (0, 2));
}

#[cargo_test]
fn fresh_units_are_marked_used() {
    let (a, _b) = checkouts(&[]);
    shared(&a, "build").run();
    let mut units = Vec::new();
    for pkg in fs::read_dir(a.root().join("target/debug/build")).unwrap() {
        for unit in fs::read_dir(pkg.unwrap().path()).unwrap() {
            units.push(unit.unwrap().path());
        }
    }
    assert!(!units.is_empty());
    let long_ago = filetime::FileTime::from_unix_time(1_000_000, 0);
    for unit in &units {
        filetime::set_file_mtime(unit, long_ago).unwrap();
    }
    // 不用编也打上用过的标记，清理时不会当成没人用
    shared(&a, "build")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
    for unit in &units {
        let at = filetime::FileTime::from_last_modification_time(&fs::metadata(unit).unwrap());
        assert!(at > long_ago, "{}", unit.display());
    }
}

#[cargo_test]
fn outputs_a_killed_warm_left_aside_are_put_back_first() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    shared(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    // 找到 bar 库单元的输出目录，照预热被杀时的样子摆好：
    // 产物挪开、原位置留下半个 rlib，再写上日志
    let build = b.root().join("target/debug/build/bar");
    let unit = fs::read_dir(&build)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|d| {
            fs::read_dir(d.join("out")).is_ok_and(|mut l| {
                l.any(|f| f.unwrap().file_name().to_string_lossy().ends_with(".rlib"))
            })
        })
        .unwrap();
    let out = unit.join("out");
    let mut names = Vec::new();
    for f in fs::read_dir(&out).unwrap() {
        let name = f.unwrap().file_name().into_string().unwrap();
        fs::rename(out.join(&name), out.join(format!("{name}.crateshare-warm"))).unwrap();
        names.push(name);
    }
    let rlib = names.iter().find(|n| n.ends_with(".rlib")).unwrap().clone();
    fs::write(out.join(&rlib), b"half").unwrap();
    fs::write(out.join("bar.d"), b"warm").unwrap();
    let lock = b.root().join("target/debug/.cargo-build-lock");
    let journal = b.root().join("target/crateshare/warm-journal");
    fs::write(
        &journal,
        format!(
            "{}\n{}\n{}\n",
            lock.display(),
            out.display(),
            names.join("\n")
        ),
    )
    .unwrap();

    shared(&b, "build")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
    assert!(!journal.exists());
    let mut now: Vec<String> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    now.sort();
    names.sort();
    assert_eq!(now, names);
    assert_ne!(fs::read(out.join(&rlib)).unwrap(), b"half");
    assert_eq!(run(&b, "debug"), "hello\n");
}

#[cargo_test]
fn fresh_builds_open_no_session() {
    // 什么都不用编、不用跑的构建不读写共享记录：大工作区的无改动构建和关掉共享一样快
    let (a, _b) = script_checkouts(DECLARING_SCRIPT);
    shared(&a, "build").run();
    let private = a.root().join("target/crateshare");
    let stamps = || {
        ["units.json", "index.json", "last-build.json"].map(|f| {
            fs::metadata(private.join(f))
                .and_then(|m| m.modified())
                .unwrap()
        })
    };
    let before = stamps();
    std::thread::sleep(std::time::Duration::from_millis(20));
    shared(&a, "build -v")
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();
    assert_eq!(stamps(), before);
}

#[cargo_test]
fn why_units_were_compiled_is_recorded() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    shared(&b, "build").run();
    b.change_file(
        "bar/src/lib.rs",
        r#"pub fn greet() -> &'static str { "edited" }"#,
    );
    shared(&b, "build").run();
    let text = fs::read_to_string(b.root().join("target/crateshare/last-build.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let why: Vec<(String, String)> = v["compiled"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["unit"].as_str().unwrap().to_owned(),
                c["why"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    // bar 的源文件改了；foo 依赖的 bar 变了，库里没有这个组合
    assert_eq!(
        why,
        [
            (
                "bar 0.1.0 (lib)".to_owned(),
                "`bar/src/lib.rs` changed".to_owned()
            ),
            (
                "foo 0.1.0 (bin \"foo\")".to_owned(),
                "its dependency `bar` changed".to_owned()
            ),
        ]
    );
    assert!(v["finished_at"].as_u64().unwrap() > 0);
}

#[cfg(unix)]
#[cargo_test]
fn outputs_a_killed_warm_left_that_cannot_be_put_back_stop_the_build() {
    use std::os::unix::fs::PermissionsExt;
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    shared(&b, "build").run();
    let build = b.root().join("target/debug/build/bar");
    let out = fs::read_dir(&build)
        .unwrap()
        .map(|e| e.unwrap().path().join("out"))
        .find(|o| {
            fs::read_dir(o).is_ok_and(|mut l| {
                l.any(|f| f.unwrap().file_name().to_string_lossy().ends_with(".rlib"))
            })
        })
        .unwrap();
    let rlib = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .find(|n| n.ends_with(".rlib"))
        .unwrap();
    fs::rename(out.join(&rlib), out.join(format!("{rlib}.crateshare-warm"))).unwrap();
    fs::write(out.join(&rlib), b"half").unwrap();
    let lock = b.root().join("target/debug/.cargo-build-lock");
    fs::write(
        b.root().join("target/crateshare/warm-journal"),
        format!("{}\n{}\n{rlib}\n", lock.display(), out.display()),
    )
    .unwrap();
    // 输出目录只读：放不回也删不掉，构建要停下，不能拿半个 rlib 判新鲜
    fs::set_permissions(&out, fs::Permissions::from_mode(0o555)).unwrap();
    shared(&b, "build")
        .with_status(101)
        .with_stderr_contains("[ERROR] crateshare: cannot put back, nor remove, [..]")
        .run();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
    shared(&b, "build").run();
    assert_ne!(fs::read(out.join(&rlib)).unwrap(), b"half");
    assert_eq!(run(&b, "debug"), "hello\n");
}

#[cargo_test]
fn outputs_a_killed_warm_left_from_a_store_now_gone_are_rebuilt() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    shared(&b, "build").run();
    let build = b.root().join("target/debug/build/bar");
    let out = fs::read_dir(&build)
        .unwrap()
        .map(|e| e.unwrap().path().join("out"))
        .find(|o| {
            fs::read_dir(o).is_ok_and(|mut l| {
                l.any(|f| f.unwrap().file_name().to_string_lossy().ends_with(".rlib"))
            })
        })
        .unwrap();
    let mut names = Vec::new();
    for f in fs::read_dir(&out).unwrap() {
        let name = f.unwrap().file_name().into_string().unwrap();
        fs::rename(out.join(&name), out.join(format!("{name}.crateshare-warm"))).unwrap();
        names.push(name);
    }
    let lock = b.root().join("target/debug/.cargo-build-lock");
    fs::write(
        b.root().join("target/crateshare/warm-journal"),
        format!(
            "{}\n{}\n{}\n",
            lock.display(),
            out.display(),
            names.join("\n")
        ),
    )
    .unwrap();
    // 预热中断后共享库被清空：放回来的是旧库的产物，要和其他旧库产物一样重编
    let root = paths::root();
    fs::rename(root.join("store"), root.join("store-cleared")).unwrap();
    shared(&b, "build")
        .with_stderr_contains("[COMPILING] bar v0.1.0 ([..])")
        .run();
    assert_eq!(run(&b, "debug"), "hello\n");
}

#[cargo_test]
fn zero_config_cross_project_default_store_shares_registry_deps() {
    // 完全不写 .cargo/config.toml、不建 git 仓库：两个独立项目自动共用
    // $CARGO_HOME/crateshare/store，且默认即享 fast-dev 加速
    Package::new("shared_dep", "0.1.0")
        .file("src/lib.rs", "pub fn val() -> u32 { 42 }")
        .publish();
    let proj_a = project_in("proj_a")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "proj_a"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            shared_dep = "0.1.0"
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", shared_dep::val()); }",
        )
        .build();
    let proj_b = project_in("proj_b")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "proj_b"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            shared_dep = "0.1.0"
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"b:{}\", shared_dep::val()); }",
        )
        .build();

    shared(&proj_a, "build -v")
        .env("CARGO_INCREMENTAL", "1")
        .with_stderr_contains("[..]-Z embed-metadata=no[..]")
        .with_stderr_contains("[..]-C debuginfo=line-tables-only[..]")
        .run();
    assert_eq!(report(&proj_a), (0, 2));
    assert!(paths::home().join(".cargo/crateshare/store").is_dir());

    // 独立项目 B 零配置直接恢复 registry 依赖 shared_dep，只编自己的 proj_b
    shared(&proj_b, "build").env("CARGO_INCREMENTAL", "1").run();
    assert_eq!(report(&proj_b), (1, 1));
    let out = std::process::Command::new(proj_b.root().join("target/debug/proj_b"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "b:42\n");

    // 显式 fast-dev = false 时切回保守模式（不注 -Z embed-metadata=no 与 line-tables-only）
    let proj_c = project_in("proj_c")
        .file(".cargo/config.toml", "[crateshare]\nfast-dev = false\n")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "proj_c"
            version = "0.1.0"
            edition = "2021"
            "#,
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    shared(&proj_c, "build -v")
        .env("CARGO_INCREMENTAL", "1")
        .with_stderr_does_not_contain("[..]-Z embed-metadata=no[..]")
        .with_stderr_does_not_contain("[..]-C debuginfo=line-tables-only[..]")
        .run();
}

#[cargo_test]
fn check_and_doc_reuse_build_external_dependencies() {
    Package::new("ext_leaf", "0.1.0")
        .file("src/lib.rs", "pub fn leaf() -> u32 { 7 }")
        .publish();
    Package::new("ext_mid", "0.1.0")
        .dep("ext_leaf", "0.1.0")
        .file("src/lib.rs", "pub fn mid() -> u32 { ext_leaf::leaf() + 1 }")
        .publish();
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\n",
    )
    .unwrap();
    let manifest = r#"
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2021"
        [dependencies]
        ext_mid = "0.1.0"
    "#;
    let a = project_in("chk_a")
        .file("Cargo.toml", manifest)
        .file("src/lib.rs", "pub fn run() -> u32 { ext_mid::mid() }")
        .build();
    let b = project_in("chk_b")
        .file("Cargo.toml", manifest)
        .file("src/lib.rs", "pub fn run() -> u32 { ext_mid::mid() + 10 }")
        .build();

    // 1. 先 build 一次，随后同一副本里的 check、doc --no-deps 与带依赖的完整 cargo doc
    //    绝不再重编外部依赖，且完整 doc 下 rustdoc 的 -C metadata 与 Build 产出的 .rmeta 一致
    shared(&a, "build").run();
    shared(&a, "check")
        .with_stderr_does_not_contain("[CHECKING] ext_leaf")
        .with_stderr_does_not_contain("[CHECKING] ext_mid")
        .with_stderr_does_not_contain("[COMPILING] ext_leaf")
        .with_stderr_does_not_contain("[COMPILING] ext_mid")
        .run();
    shared(&a, "doc --no-deps")
        .with_stderr_does_not_contain("[CHECKING] ext_leaf")
        .with_stderr_does_not_contain("[CHECKING] ext_mid")
        .with_stderr_does_not_contain("[COMPILING] ext_leaf")
        .with_stderr_does_not_contain("[COMPILING] ext_mid")
        .run();
    shared(&a, "doc")
        .with_stderr_does_not_contain("[CHECKING] ext_leaf")
        .with_stderr_does_not_contain("[CHECKING] ext_mid")
        .with_stderr_does_not_contain("[COMPILING] ext_leaf")
        .with_stderr_does_not_contain("[COMPILING] ext_mid")
        .run();
    assert!(a.root().join("target/doc/app/fn.run.html").is_file());
    assert!(a.root().join("target/doc/ext_mid/fn.mid.html").is_file());

    // 2. 全新副本 B（本地代码不同）直接跑 cargo check：2 个外部依赖全部从 build 产物恢复，只 check 本地 app
    shared(&b, "check").run();
    assert_eq!(report(&b), (2, 1));

    // 2b. 模拟 cargo clippy（设置 RUSTC_WORKSPACE_WRAPPER）：第三方依赖仍复用 build 产物
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ws_wrapper = root.join("clippy-sim.sh");
        fs::write(&ws_wrapper, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        fs::set_permissions(&ws_wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let d = project_in("chk_clippy")
            .file("Cargo.toml", manifest)
            .file("src/lib.rs", "pub fn run() -> u32 { ext_mid::mid() + 20 }")
            .build();
        shared(&d, "check")
            .env("RUSTC_WORKSPACE_WRAPPER", &ws_wrapper)
            .with_stderr_does_not_contain("[CHECKING] ext_leaf")
            .with_stderr_does_not_contain("[CHECKING] ext_mid")
            .run();
        assert_eq!(report(&d).0, 2);
    }

    // 3. 关闭开关时，外部依赖按原版 Cargo 以 Check 模式运行（不复用 Build 产物）
    let c = project_in("chk_c")
        .file("Cargo.toml", manifest)
        .file("src/lib.rs", "pub fn run() -> u32 { ext_mid::mid() }")
        .build();
    shared(&c, "check")
        .env("CRATESHARE_CHECK_REUSE_BUILD", "0")
        .with_stderr_contains("[CHECKING] ext_leaf [..]")
        .with_stderr_contains("[CHECKING] ext_mid [..]")
        .run();

    // 4. [patch.crates-io] 将传递依赖替换为本地路径包时，不强行提升为 Build
    let patched = project_in("chk_patched")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            ext_mid = "0.1.0"
            [patch.crates-io]
            ext_leaf = { path = "local_leaf" }
            "#,
        )
        .file("src/lib.rs", "pub fn run() -> u32 { ext_mid::mid() }")
        .file(
            "local_leaf/Cargo.toml",
            r#"
            [package]
            name = "ext_leaf"
            version = "0.1.0"
            edition = "2021"
            "#,
        )
        .file("local_leaf/src/lib.rs", "pub fn leaf() -> u32 { 9 }")
        .build();
    shared(&patched, "check")
        .with_stderr_contains("[CHECKING] ext_leaf [..]")
        .with_stderr_contains("[CHECKING] ext_mid [..]")
        .run();

    // 5. 外部依赖声明 crate-type = ["rlib", "cdylib"] 时，冷 cargo check 绝不升为 Build
    //    （避免在缺少目标链接器的交叉检查环境中因链接 cdylib 失败）
    Package::new("ext_cdylib", "0.1.0")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "ext_cdylib"
            version = "0.1.0"
            edition = "2021"
            [lib]
            crate-type = ["rlib", "cdylib"]
            "#,
        )
        .file("src/lib.rs", "pub fn c() -> u32 { 3 }")
        .publish();
    let cdylib_app = project_in("chk_cdylib")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            ext_cdylib = "0.1.0"
            "#,
        )
        .file("src/lib.rs", "pub fn f() -> u32 { ext_cdylib::c() }")
        .build();
    shared(&cdylib_app, "check")
        .with_stderr_contains("[CHECKING] ext_cdylib [..]")
        .with_stderr_does_not_contain("[COMPILING] ext_cdylib [..]")
        .run();

    // 6. 外部纯 rlib 若声明 #[link(kind = "static")] 且缺少本地 .a，冷 cargo check
    //    必须保留原版 metadata-only Check 路径而不升为 Build 报错
    Package::new("ext_static_link", "0.1.0")
        .file(
            "src/lib.rs",
            r#"
            #[link(name = "nonexistent_crateshare_static_lib", kind = "static")]
            unsafe extern "C" {
                pub fn missing_native_fn() -> u32;
            }
            pub fn call_sig() -> unsafe extern "C" fn() -> u32 {
                missing_native_fn
            }
            "#,
        )
        .publish();
    let static_app = project_in("chk_static_link")
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            ext_static_link = "0.1.0"
            "#,
        )
        .file(
            "src/lib.rs",
            "pub fn f() -> unsafe extern \"C\" fn() -> u32 { ext_static_link::call_sig() }",
        )
        .build();
    shared(&static_app, "check")
        .with_stderr_contains("[CHECKING] ext_static_link [..]")
        .with_stderr_does_not_contain("[COMPILING] ext_static_link [..]")
        .run();

    // 7. built-deps 命中但执行期完整键未命中（例如 build.rs 切换 SDK 目录导致缺失静态库 .a）时，
    //    cargo check / doc 必须原地降级回 metadata-only Check 而不失败，且不能污染后续 cargo build
    {
        let sdk_good = root.join("sdk_good");
        let sdk_bad = root.join("sdk_bad");
        fs::create_dir_all(&sdk_good).unwrap();
        fs::create_dir_all(&sdk_bad).unwrap();
        let sdk_src = root.join("sdkdemo.rs");
        fs::write(
            &sdk_src,
            "#[unsafe(no_mangle)] pub extern \"C\" fn sdkdemo_val() -> u32 { 77 }\n",
        )
        .unwrap();
        let status = std::process::Command::new("rustc")
            .args([
                "--crate-type=staticlib",
                "--crate-name=sdkdemo",
                "--out-dir",
            ])
            .arg(&sdk_good)
            .arg(&sdk_src)
            .status()
            .unwrap();
        assert!(status.success(), "failed to compile staticlib sdkdemo");

        Package::new("ext_sdk", "0.1.0")
            .file(
                "build.rs",
                r#"
                fn main() {
                    println!("cargo:rerun-if-env-changed=DEMO_SDK_DIR");
                    if let Ok(dir) = std::env::var("DEMO_SDK_DIR") {
                        println!("cargo:rustc-link-search=native={dir}");
                    }
                }
                "#,
            )
            .file(
                "src/lib.rs",
                r#"
                #[link(name = "sdkdemo", kind = "static")]
                unsafe extern "C" {
                    pub fn sdkdemo_val() -> u32;
                }
                pub fn value() -> u32 {
                    unsafe { sdkdemo_val() }
                }
                "#,
            )
            .publish();

        let sdk_manifest = r#"
            [package]
            name = "sdk_app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            ext_sdk = "0.1.0"
        "#;
        let sdk_app = project_in("chk_sdk_a")
            .file("Cargo.toml", sdk_manifest)
            .file(
                "src/main.rs",
                "fn main() { println!(\"{}\", ext_sdk::value()); }",
            )
            .build();
        let sdk_app_b = project_in("chk_sdk_b")
            .file("Cargo.toml", sdk_manifest)
            .file(
                "src/main.rs",
                "fn main() { println!(\"{}\", ext_sdk::value() + 1); }",
            )
            .build();

        // 先用有效 SDK 目录完成 build，写入共享库与 built-deps 索引
        shared(&sdk_app, "build")
            .env("DEMO_SDK_DIR", &sdk_good)
            .run();
        let out = std::process::Command::new(sdk_app.bin("sdk_app"))
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "77\n");

        // 切到缺少 libsdkdemo.a 的空 SDK 目录跑 check / doc：虽然 built-deps 命中，
        // 执行期完整键未命中应原地降级为 metadata-only Check 并成功
        shared(&sdk_app, "check")
            .env("DEMO_SDK_DIR", &sdk_bad)
            .run();
        shared(&sdk_app, "doc --no-deps")
            .env("DEMO_SDK_DIR", &sdk_bad)
            .run();
        shared(&sdk_app_b, "check")
            .env("DEMO_SDK_DIR", &sdk_bad)
            .run();

        // 干净副本在空 SDK 目录跑 cargo fix（强制重编禁用共享会话）：
        // 建图前即排除强制重编，且执行期兜底降级独立于共享会话，绝不尝试打包缺失的 libsdkdemo.a
        let sdk_app_fix = project_in("chk_sdk_fix")
            .file("Cargo.toml", sdk_manifest)
            .file(
                "src/main.rs",
                "fn main() { println!(\"{}\", ext_sdk::value() + 2); }",
            )
            .build();
        shared(
            &sdk_app_fix,
            "fix --bin sdk_app --allow-no-vcs --allow-dirty",
        )
        .env("DEMO_SDK_DIR", &sdk_bad)
        .run();
        let mut stack = vec![sdk_app_fix.root().join("target")];
        let mut found_rlib = false;
        let mut found_rmeta = false;
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with("libext_sdk") && name.ends_with(".rlib") {
                        found_rlib = true;
                    }
                    if name.starts_with("libext_sdk") && name.ends_with(".rmeta") {
                        found_rmeta = true;
                    }
                }
            }
        }
        assert!(found_rmeta, "cargo fix should emit libext_sdk .rmeta");
        assert!(!found_rlib, "cargo fix must never emit libext_sdk .rlib");

        // 在空 SDK 目录跑真正的 cargo build 必须失败（不能误复用旧 sdk_good 的 .rlib）
        shared(&sdk_app, "build")
            .env("DEMO_SDK_DIR", &sdk_bad)
            .with_status(101)
            .with_stderr_contains("[ERROR] could not find native static library `sdkdemo`[..]")
            .run();

        // 切回有效 SDK 目录跑 cargo build 仍可正常恢复并链接运行
        shared(&sdk_app, "build")
            .env("DEMO_SDK_DIR", &sdk_good)
            .run();
        let out = std::process::Command::new(sdk_app.bin("sdk_app"))
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "77\n");
    }

    // 8. 共享库里已构建产物被清空后，后续冷 cargo check 自动回退原版 Check 路径
    fs::remove_dir_all(root.join("store")).unwrap();
    let cold_after_clear = project_in("chk_after_clear")
        .file("Cargo.toml", manifest)
        .file("src/lib.rs", "pub fn run() -> u32 { ext_mid::mid() + 30 }")
        .build();
    shared(&cold_after_clear, "check")
        .with_stderr_contains("[CHECKING] ext_leaf [..]")
        .with_stderr_contains("[CHECKING] ext_mid [..]")
        .run();
}

/// Compiles `sdkdemo` as a static library into a `good` directory and leaves
/// a `bad` one empty: a build script pointing `rustc` at `bad` cannot link it.
fn sdk_dirs(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let good = root.join("sdk_good");
    let bad = root.join("sdk_bad");
    fs::create_dir_all(&good).unwrap();
    fs::create_dir_all(&bad).unwrap();
    let src = root.join("sdkdemo.rs");
    fs::write(
        &src,
        "#[unsafe(no_mangle)] pub extern \"C\" fn sdkdemo_val() -> u32 { 77 }\n",
    )
    .unwrap();
    let status = std::process::Command::new("rustc")
        .args([
            "--crate-type=staticlib",
            "--crate-name=sdkdemo",
            "--out-dir",
        ])
        .arg(&good)
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success(), "failed to compile staticlib sdkdemo");
    (good, bad)
}

#[cargo_test]
fn check_with_a_target_reuses_build_entries_and_settles_when_they_miss() {
    // 带 `--target` 时库是目标单元（本机三元组也一样），build 脚本与过程宏才是本机单元：
    // check 同样复用 build 的条目；条目对不上而退回只检查的库，之后不再每次重检，也能被别的副本直接恢复
    Package::new("xt_leaf", "0.1.0")
        .file("src/lib.rs", "pub fn leaf() -> u32 { 7 }")
        .publish();
    Package::new("xt_mid", "0.1.0")
        .dep("xt_leaf", "0.1.0")
        .file("src/lib.rs", "pub fn mid() -> u32 { xt_leaf::leaf() + 1 }")
        .publish();
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\n",
    )
    .unwrap();
    let target = rustc_host();
    let build = format!("build --target {target}");
    let check = format!("check --target {target}");

    // 1. 一个副本 build，另一个全新副本 check：两个外部库都从 build 的条目恢复，只检查本地代码
    let manifest = r#"
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2021"
        [dependencies]
        xt_mid = "0.1.0"
    "#;
    let a = project_in("xt_a")
        .file("Cargo.toml", manifest)
        .file("src/lib.rs", "pub fn run() -> u32 { xt_mid::mid() }")
        .build();
    let b = project_in("xt_b")
        .file("Cargo.toml", manifest)
        .file("src/lib.rs", "pub fn run() -> u32 { xt_mid::mid() + 10 }")
        .build();
    shared(&a, &build).run();
    shared(&b, &check).run();
    assert_eq!(report(&b), (2, 1), "{}", not_stored(&b));
    shared(&b, &check)
        .with_stderr_does_not_contain("[CHECKING] [..]")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();

    // 2. build 脚本换了 SDK 目录，完整键对不上：库退回只检查并成功
    let (good, bad) = sdk_dirs(&root);
    Package::new("xt_sdk", "0.1.0")
        .file(
            "build.rs",
            r#"
            fn main() {
                println!("cargo:rerun-if-env-changed=DEMO_SDK_DIR");
                if let Ok(dir) = std::env::var("DEMO_SDK_DIR") {
                    println!("cargo:rustc-link-search=native={dir}");
                }
            }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
            #[link(name = "sdkdemo", kind = "static")]
            unsafe extern "C" {
                pub fn sdkdemo_val() -> u32;
            }
            pub fn value() -> u32 {
                unsafe { sdkdemo_val() }
            }
            "#,
        )
        .publish();
    let sdk_manifest = r#"
        [package]
        name = "sdk_app"
        version = "0.1.0"
        edition = "2021"
        [dependencies]
        xt_sdk = "0.1.0"
    "#;
    let sdk_a = project_in("xt_sdk_a")
        .file("Cargo.toml", sdk_manifest)
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", xt_sdk::value()); }",
        )
        .build();
    let sdk_b = project_in("xt_sdk_b")
        .file("Cargo.toml", sdk_manifest)
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", xt_sdk::value() + 1); }",
        )
        .build();
    shared(&sdk_a, &build).env("DEMO_SDK_DIR", &good).run();
    shared(&sdk_a, &check).env("DEMO_SDK_DIR", &bad).run();

    // 3. 退回的库没有 `.rlib`，以往每次 check 都因此重检它；现在无改动时不再重编
    shared(&sdk_a, &check)
        .env("DEMO_SDK_DIR", &bad)
        .with_stderr_does_not_contain("[CHECKING] [..]")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();

    // 4. 退回时检查的结果也入库：另一个全新副本直接恢复，不再自己检查一遍
    shared(&sdk_b, &check).env("DEMO_SDK_DIR", &bad).run();
    let compiled = last_build(&sdk_b)["compiled"].to_string();
    assert!(!compiled.contains("xt_sdk 0.1.0 (lib)"), "{compiled}");
    assert_eq!(report(&sdk_b).1, 1, "{compiled}");

    // 5. 退回的库不会被真正的 build 当作新鲜的：空目录里 build 失败，换回有效目录照常链接运行
    shared(&sdk_a, &build)
        .env("DEMO_SDK_DIR", &bad)
        .with_status(101)
        .with_stderr_contains("[ERROR] could not find native static library `sdkdemo`[..]")
        .run();
    shared(&sdk_a, &build).env("DEMO_SDK_DIR", &good).run();
    let bin = sdk_a
        .root()
        .join("target")
        .join(&target)
        .join("debug")
        .join("sdk_app");
    let out = std::process::Command::new(bin).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "77\n");
}

#[cfg(unix)]
#[cargo_test]
fn parallel_builds_deduplicate_cold_unit_compilation() {
    use std::os::unix::fs::PermissionsExt;
    let (a, b) = checkouts(&[]);
    let root = paths::root();
    let count_log = root.join("bar-compiles.log");
    let started_marker = root.join("bar-started");
    let wrapper = root.join("slow-wrapper.sh");
    // 仅在真正编译 bar 时写启动标记、停顿 1.2 秒模拟编译耗时并记数；
    // 若第二个副本命中单飞锁并从共享库恢复，则 bar 只应被编译 1 次
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             is_bar=0\n\
             prev=\"\"\n\
             for arg in \"$@\"; do\n\
               if [ \"$prev\" = \"--crate-name\" ] && [ \"$arg\" = \"bar\" ]; then\n\
                 is_bar=1\n\
               fi\n\
               prev=\"$arg\"\n\
             done\n\
             if [ \"$is_bar\" = \"1\" ]; then\n\
               echo 1 >> '{}'\n\
               touch '{}'\n\
               sleep 1.2\n\
             fi\n\
             exec \"$@\"\n",
            count_log.display(),
            started_marker.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let a_dir = a.root();
    let b_dir = b.root();
    let cargo_bin = cargo_exe();
    let home = paths::home().join(".cargo");
    let wrapper_a = wrapper.clone();
    let cargo_a = cargo_bin.clone();
    let home_a = home.clone();

    let thread_a = std::thread::spawn(move || {
        std::process::Command::new(&cargo_a)
            .arg("build")
            .current_dir(&a_dir)
            .env("CARGO_HOME", &home_a)
            .env("CRATESHARE", "1")
            .env("RUSTC_WRAPPER", &wrapper_a)
            .output()
            .unwrap()
    });

    // 等待 A 真正拿到单飞锁并开始编译 bar，再立刻拉起并发构建 B
    for _ in 0..200 {
        if started_marker.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        started_marker.exists(),
        "build A never started compiling bar"
    );

    let out_b = std::process::Command::new(&cargo_bin)
        .arg("build")
        .current_dir(&b_dir)
        .env("CARGO_HOME", &home)
        .env("CRATESHARE", "1")
        .env("RUSTC_WRAPPER", &wrapper)
        .output()
        .unwrap();
    let out_a = thread_a.join().unwrap();
    assert!(
        out_a.status.success(),
        "build A failed: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert!(
        out_b.status.success(),
        "build B failed: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );

    let compiles = fs::read_to_string(&count_log).unwrap().lines().count();
    assert_eq!(
        compiles, 1,
        "bar should be compiled only once across concurrent builds"
    );
    let (restored_b, _published_b) = report(&b);
    assert!(
        restored_b >= 1,
        "build B should restore bar after waiting on the unit lock; report={:?}",
        report(&b)
    );
    assert_eq!(run(&a, "debug"), "hello\n");
    assert_eq!(run(&b, "debug"), "hello\n");
}

/// A workspace whose members `a` and `b` depend on `dep`, `b` with its
/// feature `loud`; programs and tests print whether `dep` has it.
fn unifying(config: &str) -> Project {
    let member = |name: &str, features: &str| {
        format!(
            r#"
                [package]
                name = "{name}"
                version = "0.1.0"
                edition = "2021"

                [features]
                extra = []

                [dependencies]
                dep = {{ path = "../dep"{features} }}
            "#
        )
    };
    let main = r#"
        fn main() { println!("loud={} extra={}", dep::LOUD, cfg!(feature = "extra")); }
        #[test] fn t() { println!("loud={} extra={}", dep::LOUD, cfg!(feature = "extra")); }
    "#;
    project_in("unify")
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["a", "b", "dep"]
                resolver = "2"

                [profile.dist]
                inherits = "release"
            "#,
        )
        .file(
            ".cargo/config.toml",
            &format!("[crateshare]\nstore = \"../../store\"\n{config}"),
        )
        .file("a/Cargo.toml", &member("a", ""))
        .file("a/src/main.rs", main)
        .file("b/Cargo.toml", &member("b", r#", features = ["loud"]"#))
        .file("b/src/main.rs", main)
        .file(
            "dep/Cargo.toml",
            r#"
                [package]
                name = "dep"
                version = "0.1.0"
                edition = "2021"

                [features]
                loud = []
            "#,
        )
        .file(
            "dep/src/lib.rs",
            r#"pub const LOUD: bool = cfg!(feature = "loud");"#,
        )
        .build()
}

#[cargo_test]
fn unify_features_compiles_a_dependency_once_for_all_tests() {
    let p = unifying("unify-features = true\n");
    shared(&p, "test -p a -- --nocapture")
        .with_stdout_contains("loud=true extra=false")
        .run();
    // 换一个包测，依赖不再编第二份
    shared(&p, "test -p b -- --nocapture")
        .with_stdout_contains("loud=true extra=false")
        .with_stderr_does_not_contain("[COMPILING] dep v0.1.0 ([ROOT]/unify/foo/dep)")
        .run();
}

#[cargo_test]
fn unify_features_leaves_programs_private_profiles_and_feature_flags_alone() {
    let p = unifying("unify-features = true\n");
    shared(&p, "run -p a")
        .with_stdout_data("loud=false extra=false\n")
        .run();
    shared(&p, "test -p a --profile dist -- --nocapture")
        .with_stdout_contains("loud=false extra=false")
        .run();
    shared(&p, "test -p a --features extra -- --nocapture")
        .with_stdout_contains("loud=false extra=true")
        .run();
}

#[cargo_test]
fn features_are_not_unified_by_default() {
    let p = unifying("");
    shared(&p, "test -p a -- --nocapture")
        .with_stdout_contains("loud=false extra=false")
        .run();
    let p = unifying("unify-features = true\n");
    shared(&p, "test -p a -- --nocapture")
        .env("CRATESHARE", "0")
        .with_stdout_contains("loud=false extra=false")
        .run();
}

/// Finds the `.rmeta` file emitted for `crate_name` under `build_dir`.
fn find_rmeta(build_dir: &Path, crate_name: &str) -> std::path::PathBuf {
    let prefix = format!("lib{crate_name}-");
    let mut stack = vec![build_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".rmeta"))
            {
                return path;
            }
        }
    }
    panic!(
        "no .rmeta found for `{crate_name}` in {}",
        build_dir.display()
    );
}

/// Collects `(dev, ino)` of every `metadata.rmeta` under `dir`.
#[cfg(unix)]
fn shared_metadata_inodes(dir: &Path) -> Vec<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else if path.file_name().and_then(|n| n.to_str()) == Some("metadata.rmeta") {
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    out.push((meta.dev(), meta.ino()));
                }
            }
        }
    }
    out
}

#[cargo_test]
fn shared_incremental_rmeta_mtime_never_regresses_across_checkouts() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();

    let make = |dir: &str| {
        project_in(dir)
            .file(
                "Cargo.toml",
                r#"
                [workspace]
                members = ["core-lib", "mid-lib", "app-lib"]
                resolver = "2"

                [profile.release]
                opt-level = 1
                incremental = true
                lto = "off"
                "#,
            )
            .file(
                "core-lib/Cargo.toml",
                r#"
                [package]
                name = "core-lib"
                version = "0.1.0"
                edition = "2021"
                "#,
            )
            .file("core-lib/README.md", "v1\n")
            .file("core-lib/src/lib.rs", "pub fn val() -> u32 { 1 }\n")
            .file(
                "mid-lib/Cargo.toml",
                r#"
                [package]
                name = "mid-lib"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                core-lib = { path = "../core-lib" }
                "#,
            )
            .file(
                "mid-lib/src/lib.rs",
                "pub fn mid_val() -> u32 { core_lib::val() + 10 }\n",
            )
            .file(
                "app-lib/Cargo.toml",
                r#"
                [package]
                name = "app-lib"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                core-lib = { path = "../core-lib" }
                mid-lib = { path = "../mid-lib" }
                "#,
            )
            .file(
                "app-lib/src/lib.rs",
                r#"
                pub fn total() -> u32 {
                    core_lib::val() + mid_lib::mid_val()
                }

                #[test]
                fn check_total() {
                    assert_eq!(total(), 12);
                }
                "#,
            )
            .build()
    };

    let (a, b) = (make("a"), make("b"));
    let incremental = |p: &Project, args: &str| {
        let mut e = shared(p, args);
        e.env("CARGO_INCREMENTAL", "1");
        e
    };
    // T0: 副本 b 在 V1 下编完并入库
    incremental(&b, "test --release -p app-lib --lib").run();

    // T1: 副本 a 把 core-lib 改到 V2 并编译，向共享增量目录写入 V2 的 metadata.rmeta
    let core_v2 = "pub fn val() -> u32 { 1 }\npub fn extra() -> u32 { 2 }\n";
    a.change_file("core-lib/src/lib.rs", core_v2);
    incremental(&a, "build --release -p core-lib --lib").run();

    // 等待超过文件系统时间粒度，使 T2 严格晚于 T1
    std::thread::sleep(std::time::Duration::from_millis(1200));

    // T2: 副本 b 仍在 V1，清 target 后经 store 恢复，mid-lib 获得晚于 T1 的 mtime
    fs::remove_dir_all(b.root().join("target")).unwrap();
    incremental(&b, "test --release -p app-lib --lib").run();
    let mid_rmeta = find_rmeta(&b.root().join("target/release/build"), "mid_lib");
    let mid_mtime_t2 =
        filetime::FileTime::from_last_modification_time(&fs::symlink_metadata(&mid_rmeta).unwrap());

    std::thread::sleep(std::time::Duration::from_millis(1200));

    // T3: 副本 b 切到与 a 相同的 V2 源码，改非编译文件令 store 未命中从而走 rustc + 共享增量
    b.change_file("core-lib/src/lib.rs", core_v2);
    b.change_file("core-lib/README.md", "v2-miss-store\n");
    incremental(&b, "build --release -p core-lib --lib").run();

    let core_rmeta = find_rmeta(&b.root().join("target/release/build"), "core_lib");
    let core_meta = fs::symlink_metadata(&core_rmeta).unwrap();
    let core_mtime_t3 = filetime::FileTime::from_last_modification_time(&core_meta);
    assert!(
        core_mtime_t3 > mid_mtime_t2,
        "core-lib .rmeta mtime regressed: core={core_mtime_t3:?}, mid_t2={mid_mtime_t2:?}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            core_meta.nlink(),
            1,
            "core-lib .rmeta must be detached from shared incremental cache"
        );
        let store_root = fs::read_dir(root.join("store"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.join("checkouts").is_dir())
            .unwrap();
        let shared_inodes = shared_metadata_inodes(&store_root.join("shared-incremental"));
        assert!(
            !shared_inodes.is_empty(),
            "shared-incremental should hold metadata.rmeta sessions"
        );
        assert!(
            !shared_inodes.contains(&(core_meta.dev(), core_meta.ino())),
            "core-lib .rmeta must not share an inode with shared-incremental"
        );
    }
    let (_, published_t3) = report(&b);
    assert!(published_t3 >= 1, "T3 should publish core-lib into store");
    assert!(
        !not_stored(&b).contains("output changed while storing"),
        "not_published should not report ctime race: {}",
        not_stored(&b)
    );
    // 验证写回 store 的条目 stats.json 记录了校准后的 .rmeta mtime
    let units_text = fs::read_to_string(b.root().join("target/crateshare/units.json")).unwrap();
    let units_json: serde_json::Value = serde_json::from_str(&units_text).unwrap();
    let core_entry_dir = units_json
        .as_object()
        .unwrap()
        .iter()
        .find(|(k, _)| k.contains("/core-lib/"))
        .and_then(|(_, v)| v["entry"].as_str())
        .expect("core-lib unit should record its published store entry");
    let stats_text = fs::read_to_string(Path::new(core_entry_dir).join("stats.json")).unwrap();
    let stats_json: serde_json::Value = serde_json::from_str(&stats_text).unwrap();
    let mid_t2_nanos = i128::from(mid_mtime_t2.unix_seconds()) * 1_000_000_000
        + i128::from(mid_mtime_t2.nanoseconds());
    let stored_rmeta_mtime = stats_json
        .as_object()
        .unwrap()
        .iter()
        .find(|(name, _)| name.ends_with(".rmeta"))
        .and_then(|(_, v)| v["mtime"].as_i64())
        .map(i128::from)
        .expect("published store stats should include .rmeta mtime");
    assert!(
        stored_rmeta_mtime > mid_t2_nanos,
        "stored .rmeta stats mtime regressed: stored={stored_rmeta_mtime}, mid_t2={mid_t2_nanos}"
    );

    // T4: 触发编译 app-lib；Cargo 必须因 core-lib .rmeta 更新而重编 mid-lib，不再报 E0463
    b.change_file(
        "app-lib/src/lib.rs",
        r#"
        pub fn total() -> u32 {
            core_lib::val() + mid_lib::mid_val() + core_lib::extra()
        }

        #[test]
        fn check_total() {
            assert_eq!(total(), 14);
        }
        "#,
    );
    incremental(&b, "test --release -p app-lib --lib")
        .with_stderr_contains("[COMPILING] mid-lib [..]")
        .with_stderr_does_not_contain("E0463")
        .run();

    // T5: 刚编完的流水线下游不得被误判过期而二次重编
    incremental(&b, "test --release -p app-lib --lib")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
}

#[cargo_test]
fn store_inside_main_checkout_shares_incremental_workspace_units_with_worktree() {
    let make = |dir: &str| {
        project_in(dir)
            .file(
                "app/Cargo.toml",
                r#"
                [workspace]
                members = ["core", "bin"]
                resolver = "2"

                [profile.release]
                opt-level = 1
                incremental = true
                lto = "off"
                "#,
            )
            .file(
                "app/core/Cargo.toml",
                r#"
                [package]
                name = "core"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                engine = { path = "../../engine" }
                "#,
            )
            .file(
                "app/core/src/lib.rs",
                "pub fn answer() -> u32 { engine::base() + 1 }\n",
            )
            .file(
                "app/bin/Cargo.toml",
                r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                core = { path = "../core" }
                "#,
            )
            .file(
                "app/bin/src/main.rs",
                "fn main() { println!(\"{}\", core::answer()); }\n",
            )
            .file(
                "engine/Cargo.toml",
                r#"
                [workspace]

                [package]
                name = "engine"
                version = "0.1.0"
                edition = "2021"
                "#,
            )
            .file("engine/src/lib.rs", "pub fn base() -> u32 { 41 }\n")
            .build()
    };

    // 主副本根目录内放共享库，工作副本放在主副本子目录下（模拟主目录 + 子目录 worktree）
    let main_proj = make("main-repo");
    fs::create_dir_all(main_proj.root().join(".cargo")).unwrap();
    fs::write(
        main_proj.root().join(".cargo/config.toml"),
        "[crateshare]\nstore = \".shared-store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let wt_proj = make("main-repo/foo/.worktrees/wt1");

    let build_app = |p: &Project| {
        let mut e = p.cargo("build --release");
        e.cwd(p.root().join("app"))
            .env("CRATESHARE", "1")
            .env("CARGO_INCREMENTAL", "1");
        e
    };
    let read_report = |p: &Project| -> serde_json::Value {
        let text =
            fs::read_to_string(p.root().join("app/target/crateshare/last-build.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    };

    // 提前放一个旧版 v4 目录确认本次使用 FORMAT=5 的 v5 目录且互不干扰
    let store_base = main_proj.root().join(".shared-store");
    fs::create_dir_all(store_base.join("v4/units")).unwrap();

    // 1. 主副本编译并入库
    build_app(&main_proj).run();
    assert!(
        store_base.join("v5/units").is_dir(),
        "store should use format v5"
    );
    let r_main = read_report(&main_proj);
    assert_eq!(r_main["restored"].as_u64(), Some(0), "{r_main}");
    assert_eq!(r_main["published"].as_u64(), Some(3), "{r_main}");

    // 2. 子目录工作副本直接从 store 恢复全部 3 个单元（含启用增量的工作区成员）
    build_app(&wt_proj).run();
    let r_wt = read_report(&wt_proj);
    assert_eq!(r_wt["restored"].as_u64(), Some(3), "{r_wt}");
    assert_eq!(r_wt["published"].as_u64(), Some(0), "{r_wt}");
    assert_eq!(
        r_wt["compiled"].as_array().map(Vec::len),
        Some(0),
        "worktree should restore all units without compiling: {r_wt}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let restored_rmeta = find_rmeta(&wt_proj.root().join("app/target/release/build"), "core");
        assert_eq!(fs::symlink_metadata(&restored_rmeta).unwrap().nlink(), 1);
    }

    // 3. 反向：工作副本修改并编译后，主副本也能直接从 store 恢复
    let updated = "pub fn answer() -> u32 { engine::base() + 2 }\n";
    wt_proj.change_file("app/core/src/lib.rs", updated);
    build_app(&wt_proj).run();

    main_proj.change_file("app/core/src/lib.rs", updated);
    build_app(&main_proj).run();
    let r_main2 = read_report(&main_proj);
    assert!(
        r_main2["restored"].as_u64().unwrap_or(0) >= 2,
        "main checkout should restore units compiled in worktree: {r_main2}"
    );
    assert_eq!(
        r_main2["compiled"].as_array().map(Vec::len),
        Some(0),
        "main checkout should not recompile units already built in worktree: {r_main2}"
    );
}

#[cargo_test]
fn shared_incremental_check_isolates_rmeta_across_checkouts() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[crateshare]\nstore = \"store\"\nshare-incremental = true\n",
    )
    .unwrap();
    let (a, b) = (
        checkout("a", &[("bar/README.md", "v1\n")]),
        checkout("b", &[("bar/README.md", "v1\n")]),
    );
    let check = |p: &Project| {
        let mut e = shared(p, "check");
        e.env("CARGO_INCREMENTAL", "1");
        e
    };

    check(&a).run();
    let a_rmeta = find_rmeta(&a.root().join("target/debug/build"), "bar");
    let a_meta_before = fs::symlink_metadata(&a_rmeta).unwrap();
    let a_mtime_before = filetime::FileTime::from_last_modification_time(&a_meta_before);
    #[cfg(unix)]
    let a_id_before = {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(a_meta_before.nlink(), 1);
        (a_meta_before.dev(), a_meta_before.ino())
    };

    std::thread::sleep(std::time::Duration::from_millis(1200));

    // 改非编译文件令 b 未命中 store，走 rustc + shared-incremental 并触发 Check 模式的 mtime 刷新
    b.change_file("bar/README.md", "v2-miss\n");
    check(&b).run();
    let b_rmeta = find_rmeta(&b.root().join("target/debug/build"), "bar");
    let b_meta = fs::symlink_metadata(&b_rmeta).unwrap();
    let a_mtime_after =
        filetime::FileTime::from_last_modification_time(&fs::symlink_metadata(&a_rmeta).unwrap());
    assert_eq!(
        a_mtime_after, a_mtime_before,
        "checkout b's check must not mutate checkout a's .rmeta mtime through a shared inode"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(b_meta.nlink(), 1);
        assert_ne!((b_meta.dev(), b_meta.ino()), a_id_before);
        let store_root = fs::read_dir(root.join("store"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.join("checkouts").is_dir())
            .unwrap();
        let shared_inodes = shared_metadata_inodes(&store_root.join("shared-incremental"));
        assert!(!shared_inodes.is_empty());
        assert!(!shared_inodes.contains(&(b_meta.dev(), b_meta.ino())));
    }

    // 副本 a 再次 check 时必须仍为 Fresh，不受副本 b 串扰
    check(&a)
        .with_stderr_does_not_contain("[CHECKING] [..]")
        .run();
}
