#!/usr/bin/env python3
"""Measures crateshare against stock Cargo on a generated workspace.

usage: e2e.py <directory holding the built cargo and cargo-crateshare> <work directory>

Two checkouts of one commit, built one after the other, then an edit in the
second: with stock Cargo; with crateshare, whose incremental caches are
shared; with crateshare, its caches not shared but warmed in the
background; and with crateshare, its caches neither shared nor warmed, for
what the two save. Checks what must hold on every platform (the second
checkout restores, the caches are shared or warmed) and prints the times
without judging them: they depend on the machine.
"""

import os
import platform
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

EXE = ".exe" if os.name == "nt" else ""
FUNCTIONS = 6000
# core、mid 和 app 的程序：第二个副本应全部恢复
UNITS = 3


def run(cmd, cwd, env, check=True):
    p = subprocess.run(cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if check and p.returncode:
        sys.exit(f"`{' '.join(map(str, cmd))}` in {cwd} failed:\n{p.stdout}")
    return p.stdout


def timed(cmd, cwd, env):
    t = time.monotonic()
    run(cmd, cwd, env)
    return time.monotonic() - t


def generate(src):
    """A workspace of three crates, with no dependency to download."""
    (src / "core/src").mkdir(parents=True)
    (src / "mid/src").mkdir(parents=True)
    (src / "app/src").mkdir(parents=True)
    (src / "Cargo.toml").write_text('[workspace]\nmembers = ["core", "mid", "app"]\nresolver = "2"\n')
    for name, deps in (("core", ""), ("mid", 'core = { path = "../core" }\n'), ("app", 'mid = { path = "../mid" }\n')):
        (src / name / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n{deps}'
        )
    lines = ["pub const MARK: u64 = 0;", "", "fn mix<const K: u32>(x: u64) -> u64 { x.rotate_left(K) ^ (x >> 3) }", ""]
    for i in range(FUNCTIONS):
        lines.append(
            f"pub fn f{i}(x: u64) -> u64 {{\n"
            f"    let v: Vec<u64> = (0..(x % 13 + 3)).map(|j| x.wrapping_mul({i} + j)).collect();\n"
            f"    v.iter().fold({i}u64{' + MARK' if i == 0 else ''}, |a, b| a ^ b) + mix::<{i % 7}>(x)\n"
            f"}}"
        )
    lines.append("pub fn all(x: u64) -> u64 {\n    let mut s = 0u64;")
    lines += [f"    s = s.wrapping_add(f{i}(x));" for i in range(FUNCTIONS)]
    lines.append("    s\n}")
    (src / "core/src/lib.rs").write_text("\n".join(lines) + "\n")
    (src / "mid/src/lib.rs").write_text("pub fn run(x: u64) -> u64 { core::all(x) ^ core::f0(x) }\n")
    (src / "app/src/main.rs").write_text('fn main() { println!("{}", mid::run(3)); }\n')


def edit(checkout, n):
    """Changes `core`; each group to its own value, so that no edit is found in the store."""
    lib = checkout / "core/src/lib.rs"
    text = lib.read_text()
    lib.write_text(re.sub(r"pub const MARK: u64 = \d+;", f"pub const MARK: u64 = {n};", text, count=1))


def restored(cargo, checkout, env):
    out = run([cargo, "crateshare", "why"], checkout, env, check=False)
    m = re.search(r"restored from the store:\s*(\d+)", out)
    return int(m[1]) if m else 0, out


def store_of(cargo, checkout, env):
    out = run([cargo, "crateshare", "status"], checkout, env, check=False)
    m = re.search(r"^store: (.+?) \(", out, re.M)
    return Path(m[1]) if m else None


def warmed(checkout):
    """Whether the checkout has an incremental cache of `core` made by `warm`."""
    for crate in (checkout / "target/debug/incremental").glob("core-*"):
        for session in crate.iterdir():
            if session.name.startswith("s-") and not session.name.endswith("-working") and session.is_dir():
                return True
    return False


def main():
    built, work = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
    work.mkdir(parents=True)
    cargo = built / f"cargo{EXE}"
    tool = built / f"cargo-crateshare{EXE}"
    stock = Path(subprocess.run(["rustup", "which", "cargo"], stdout=subprocess.PIPE, text=True, check=True).stdout.strip())
    home = work / "home"
    (home / "bin").mkdir(parents=True)
    shutil.copy2(tool, home / "bin" / f"cargo-crateshare{EXE}")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CARGO_TARGET_DIR", "CARGO_BUILD_", "CRATESHARE", "RUSTC_WRAPPER"))}
    env.update(CARGO_HOME=str(home), CARGO_TERM_COLOR="never", CARGO_INCREMENTAL="1")
    rustc = run(["rustc", "-V"], work, env).strip()
    minor = int(re.match(r"rustc 1\.(\d+)", rustc)[1])

    src = work / "src"
    generate(src)
    git = ["git", "-c", "user.name=e2e", "-c", "user.email=e2e@example.invalid"]
    run(git + ["init", "-q"], src, env)
    run(git + ["add", "-A"], src, env)
    run(git + ["commit", "-q", "-m", "e2e"], src, env)
    checkouts = {}
    for group in ("stock", "shared", "warm", "plain"):
        for c in ("a", "b"):
            dest = work / group / c
            run(["git", "clone", "-q", str(src), str(dest)], work, env)
            checkouts[group, c] = dest
    (work / "warm/.cargo").mkdir()
    (work / "warm/.cargo/config.toml").write_text("[crateshare]\nshare-incremental = false\n")
    (work / "plain/.cargo").mkdir()
    (work / "plain/.cargo/config.toml").write_text(
        "[crateshare]\nshare-incremental = false\nwarm-incremental = false\n"
    )

    rows, failures = [], []
    build = ["build", "-p", "app"]

    # 原版 Cargo
    s = {c: timed([stock] + build, checkouts["stock", c], env) for c in ("a", "b")}
    edit(checkouts["stock", "b"], 1)
    s["edit"] = timed([stock] + build, checkouts["stock", "b"], env)

    # crateshare，共享增量缓存
    sh = {c: timed([cargo] + build, checkouts["shared", c], env) for c in ("a", "b")}
    n, why = restored(cargo, checkouts["shared", "b"], env)
    whys = [("shared caches", why)]
    if n < UNITS:
        failures.append(f"the second checkout restored {n} of its {UNITS} units:\n{why}")
    edit(checkouts["shared", "b"], 2)
    sh["edit"] = timed([cargo] + build, checkouts["shared", "b"], env)
    store = store_of(cargo, checkouts["shared", "b"], env)
    shared_dirs = list(store.glob("v*/shared-incremental/*/*")) if store else []
    if minor >= 100 and not shared_dirs:
        failures.append(f"{rustc} keeps incremental caches made elsewhere, but none is shared in the store")

    # crateshare，不共享增量缓存、后台预热
    w = {c: timed([cargo] + build, checkouts["warm", c], env) for c in ("a", "b")}
    n, why = restored(cargo, checkouts["warm", "b"], env)
    whys.append(("warmed caches", why))
    if n < UNITS:
        failures.append(f"the second checkout (warming) restored {n} of its {UNITS} units:\n{why}")
    t = time.monotonic()
    while not warmed(checkouts["warm", "b"]) and time.monotonic() - t < 600:
        time.sleep(1)
    w["warm"] = time.monotonic() - t
    if not warmed(checkouts["warm", "b"]):
        failures.append("no incremental cache of `core` was warmed in the second checkout within 10 minutes")
    # 等预热整个结束：它拿着构建锁，接下来的构建本来也会等它
    edit(checkouts["warm", "b"], 3)
    w["edit"] = timed([cargo] + build, checkouts["warm", "b"], env)

    # crateshare，恢复后不共享也不预热：上面两种省下的就是这里改一行多花的
    p = {c: timed([cargo] + build, checkouts["plain", c], env) for c in ("a", "b")}
    edit(checkouts["plain", "b"], 4)
    p["edit"] = timed([cargo] + build, checkouts["plain", "b"], env)

    rows = [
        ("First checkout, first build", s["a"], sh["a"], w["a"], p["a"]),
        ("Second checkout, first build", s["b"], sh["b"], w["b"], p["b"]),
        ("Edit `core` in the second checkout", s["edit"], sh["edit"], w["edit"], p["edit"]),
    ]
    head = f"crateshare effect on {platform.system()} ({rustc}, {FUNCTIONS} functions in `core`)"
    table = [
        f"### {head}",
        "",
        "| Step | Cargo | crateshare, shared caches | crateshare, warmed caches | crateshare, neither |",
        "|---|---:|---:|---:|---:|",
    ]
    table += [f"| {name} | {a:.1f} s | {b:.1f} s | {c:.1f} s | {d:.1f} s |" for name, a, b, c, d in rows]
    table.append(f"| Warming after the second build | | | {w['warm']:.1f} s | |")
    for name, why in whys:
        table += ["", f"<details><summary><code>cargo crateshare why</code> in the second checkout, {name}</summary>", "", "```", why.strip(), "```", "</details>"]
    text = "\n".join(table) + "\n"
    print(text)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write(text)
    if failures:
        sys.exit("\n\n".join(failures))


if __name__ == "__main__":
    main()
