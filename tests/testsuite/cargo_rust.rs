//! Tests for sharing build units between the checkouts of a project.
//!
//! Every test makes two identical checkouts, `a/foo` and `b/foo`, sharing a
//! store configured in `.cargo/config.toml` above both.

use std::fs;

use crate::prelude::*;
use cargo_test_support::{Execs, Project, ProjectBuilder, paths, project_in};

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
        "[cargo-rust]\nstore = \"store\"\n",
    )
    .unwrap();
    (checkout("a", files), checkout("b", files))
}

fn shared(p: &Project, args: &str) -> Execs {
    let mut e = p.cargo(args);
    e.env("CARGO_RUST", "1");
    e
}

/// The units the last build of `p` restored and stored.
fn report(p: &Project) -> (u64, u64) {
    let text = fs::read_to_string(p.root().join("target/cargo-rust/last-build.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    (
        v["restored"].as_u64().unwrap(),
        v["published"].as_u64().unwrap(),
    )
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
fn sibling_repositories_are_shared() {
    // 工作区在 app/，路径依赖在工作区外的 engine/：metadata 要按副本根算，
    // `-p tool` 时 engine 不在解析结果里，副本根也不能变
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[cargo-rust]\nstore = \"store\"\n",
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
            fs::read_to_string(p.root().join("app/target/cargo-rust/last-build.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        (
            v["restored"].as_u64().unwrap(),
            v["published"].as_u64().unwrap(),
        )
    };
    let build = |p: &Project, args: &str| {
        let mut e = p.cargo(args);
        e.cwd(p.root().join("app")).env("CARGO_RUST", "1");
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
    // 清空共享库（同 `cargo rust clear`）：b 从旧库恢复来的单元下次构建要重来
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
        "[cargo-rust]\nenabled = false\n",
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
    shared(&b, "build").run();
    // 只有库被恢复：程序里嵌着副本自己的路径
    assert_eq!(report(&b), (1, 1));
    let out = run(&b, "debug");
    assert!(out.ends_with("b/foo\n"), "{out}");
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
    shared(&a, "build").run();
    // 第一次见到 shared.txt：先记下，不入库
    assert_eq!(report(&a), (0, 1));
    // 这次编库前就记下了 shared.txt，可以入库；程序用 a 编好的
    shared(&b, "build").run();
    assert_eq!(report(&b), (1, 1));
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
        "[cargo-rust]\nstore = \"store\"\nbuild-scripts = [\"bar\"]\n",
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
    // 第一次运行时目录还没记录过，不入库；碰一下文件让它再跑一次，这次入库
    shared(&a, "build").run();
    a.change_file("bar/data/greeting.txt", "generated");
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
    shared(&b, "build -v")
        .with_stderr_does_not_contain("[RUNNING] `[..]/build_script_build`")
        .run();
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
        "[cargo-rust]\nstore = \"store\"\nbuild-scripts = [\"bar@0.2.0\"]\n",
    )
    .unwrap();
    shared(&a, "build").run();
    shared(&b, "build -v")
        .with_stderr_contains("[RUNNING] `[..]/build_script_build`")
        .run();
    fs::write(
        &config,
        "[cargo-rust]\nstore = \"store\"\nbuild-scripts = [\"bar@0.1.0\"]\n",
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
            println!("cargo::rustc-env=EXTERNAL={}");
            std::fs::write(
                format!("{{out}}/greet.rs"),
                "pub fn greet() -> &'static str {{ include_str!(concat!(env!(\"EXTERNAL\"), \"/greeting.txt\")) }}",
            )
            .unwrap();
        }}
        "##,
        external.display()
    ));
    shared(&a, "build").run();
    let text = fs::read_to_string(a.root().join("target/cargo-rust/last-build.json")).unwrap();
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
    let out = run(&b, "debug");
    assert!(out.ends_with("b/foo/bar\n"), "{out}");
}

#[cargo_test]
fn restore_logs_read_in_part_are_merged_once() {
    let (a, _b) = checkouts(&[]);
    shared(&a, "build").run();
    let log = a.root().join("target/cargo-rust/units-999.log");
    fs::write(&log, "{bad}\n").unwrap();
    shared(&a, "build")
        .with_stderr_contains(
            "[WARNING] cargo-rust: cannot read all of the restore log `[..]units-999.log`[..]",
        )
        .run();
    assert!(!log.exists());
    assert!(
        a.root()
            .join("target/cargo-rust/units-999.log.unreadable")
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
    assert!(!b.root().join("target/cargo-rust").exists());
    assert!(!paths::root().join("store").exists());
}

#[cargo_test]
fn opt_out() {
    let (a, b) = checkouts(&[]);
    shared(&a, "build").run();
    let mut e = b.cargo("build");
    e.env("CARGO_RUST", "0").run();
    assert!(!b.root().join("target/cargo-rust").exists());
    assert_eq!(run(&b, "debug"), "hello\n");
}

/// Installs a `cargo-rust` tool that only logs how it is run.
#[cfg(unix)]
fn logging_tool() -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let log = paths::root().join("tool.log");
    let tool = paths::cargo_home().join("bin/cargo-rust");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::write(
        &tool,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    log
}

#[cfg(unix)]
#[cfg(unix)]
#[cargo_test]
fn restored_incremental_units_are_warmed() {
    let (a, b) = checkouts(&[]);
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
    let warm = b.root().join("target/cargo-rust/warm");
    let listed: Vec<_> = fs::read_dir(&warm).unwrap().flatten().collect();
    assert_eq!(listed.len(), 2);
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

    // 不预热时不列出
    fs::write(
        paths::root().join(".cargo/config.toml"),
        "[cargo-rust]\nstore = \"store\"\nwarm-incremental = false\n",
    )
    .unwrap();
    incremental(&b, "clean").run();
    incremental(&b, "build").run();
    assert_eq!(report(&b), (2, 0));
    assert!(!warm.exists());
}

#[cargo_test]
fn all_keys_of_the_table_are_known() {
    let root = paths::root();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[cargo-rust]\nstore = \"store\"\nmax-size = \"1GB\"\nwarm-incremental = false\n\
         private-profiles = [\"dist\"]\nbuild-scripts = []\n",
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
        fs::rename(out.join(&name), out.join(format!("{name}.cargo-rust-warm"))).unwrap();
        names.push(name);
    }
    let rlib = names.iter().find(|n| n.ends_with(".rlib")).unwrap().clone();
    fs::write(out.join(&rlib), b"half").unwrap();
    fs::write(out.join("bar.d"), b"warm").unwrap();
    let lock = b.root().join("target/debug/.cargo-build-lock");
    let journal = b.root().join("target/cargo-rust/warm-journal");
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
    let private = a.root().join("target/cargo-rust");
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
    let text = fs::read_to_string(b.root().join("target/cargo-rust/last-build.json")).unwrap();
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
    fs::rename(out.join(&rlib), out.join(format!("{rlib}.cargo-rust-warm"))).unwrap();
    fs::write(out.join(&rlib), b"half").unwrap();
    let lock = b.root().join("target/debug/.cargo-build-lock");
    fs::write(
        b.root().join("target/cargo-rust/warm-journal"),
        format!("{}\n{}\n{rlib}\n", lock.display(), out.display()),
    )
    .unwrap();
    // 输出目录只读：放不回也删不掉，构建要停下，不能拿半个 rlib 判新鲜
    fs::set_permissions(&out, fs::Permissions::from_mode(0o555)).unwrap();
    shared(&b, "build")
        .with_status(101)
        .with_stderr_contains("[ERROR] cargo-rust: cannot put back, nor remove, [..]")
        .run();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o755)).unwrap();
    shared(&b, "build").run();
    assert_ne!(fs::read(out.join(&rlib)).unwrap(), b"half");
    assert_eq!(run(&b, "debug"), "hello\n");
}
