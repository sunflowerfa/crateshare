#!/usr/bin/env python3
"""Correctness walk for crateshare.

Builds a small workspace in several checkouts that share a store, while
editing files and reverting them, switching commits, toggling features and
environment variables, setting modification times back, killing builds
half way and building checkouts at the same time. Every operation is also
applied to a mirror checkout built without the store (`CRATESHARE=0`, the
behavior of Cargo itself), and after every step:

* the program built in the checkout must print what the mirror's prints;
* every few steps, the libraries of the checkout must be byte for byte
  those of a fresh build of the same sources in a new directory, and a
  second build of the checkout must compile nothing.

The workspace covers the inputs the store must key or verify: a file
outside the package read by `include_str!`, a module behind `#[path]`, code
a build script generates, a procedural macro reading a file of the package
it expands in, `option_env!`, a feature, and a crate embedding the path of
its checkout, which must never be restored in another checkout.

usage: walk.py --cargo <crateshare> [--steps 60] [--seed 1] [--checkouts 3] [--dir DIR]
               [--target TRIPLE]

`--target` builds for that target, which must run here: the host's own
follows the same path as a cross build.

Exits with status 1 on the first difference, printing how to reproduce it.
"""

import argparse
import hashlib
import json
import os
import random
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

FILES = {
    "ws/Cargo.toml": """
[workspace]
members = ["crates/*"]
resolver = "2"

[profile.dev]
incremental = false
codegen-units = 1
debug = 0
""",
    "data/msg.txt": "msg-0\n",
    "engine/core/Cargo.toml": '[workspace]\n[package]\nname = "core0"\nversion = "0.1.0"\nedition = "2021"\n',
    "engine/core/src/lib.rs": """
#[path = "extra/more.rs"]
mod more;
pub use more::MORE;
pub const VALUE: u32 = 0;
pub fn value() -> u32 { VALUE * 2 }
""",
    "engine/core/src/extra/more.rs": 'pub const MORE: &str = "more-0";\n',
    "ws/crates/mid/Cargo.toml": '[package]\nname = "mid"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\ncore0 = { path = "../../../engine/core" }\n',
    "ws/crates/mid/src/lib.rs": """
pub const MSG: &str = include_str!("../../../../data/msg.txt");
pub fn total() -> u32 { core0::value() + 1 }
""",
    "ws/crates/gen/Cargo.toml": '[package]\nname = "gen"\nversion = "0.1.0"\nedition = "2021"\n',
    "ws/crates/gen/build.rs": """
fn main() {
    println!("cargo::rerun-if-changed=input.txt");
    let input = std::fs::read_to_string("input.txt").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/gen.rs"), format!("pub const GEN: &str = {:?};", input.trim())).unwrap();
}
""",
    "ws/crates/gen/input.txt": "gen-0\n",
    "ws/crates/gen/src/lib.rs": 'include!(concat!(env!("OUT_DIR"), "/gen.rs"));\n',
    "ws/crates/gen2/Cargo.toml": '[package]\nname = "gen2"\nversion = "0.1.0"\nedition = "2021"\n',
    "ws/crates/gen2/build.rs": """
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/gen2.rs"), "pub const GEN2: &str = \\"gen2\\";").unwrap();
}
""",
    "ws/crates/gen2/src/lib.rs": 'include!(concat!(env!("OUT_DIR"), "/gen2.rs"));\n',
    "ws/crates/mac/Cargo.toml": '[package]\nname = "mac"\nversion = "0.1.0"\nedition = "2021"\n[lib]\nproc-macro = true\n',
    "ws/crates/mac/src/lib.rs": """
use proc_macro::TokenStream;

/// Reads `table.txt` of the package it expands in.
#[proc_macro]
pub fn table(_: TokenStream) -> TokenStream {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let table = std::fs::read_to_string(format!("{dir}/table.txt")).unwrap_or_default();
    format!("const TABLE: &str = {:?};", table.trim()).parse().unwrap()
}
""",
    "ws/crates/paths/Cargo.toml": '[package]\nname = "paths"\nversion = "0.1.0"\nedition = "2021"\n',
    "ws/crates/paths/src/lib.rs": 'pub fn dir() -> &\'static str { env!("CARGO_MANIFEST_DIR") }\n',
    "ws/crates/app/Cargo.toml": """[package]
name = "app"
version = "0.1.0"
edition = "2021"
[features]
extra = []
[dependencies]
core0 = { path = "../../../engine/core" }
mid = { path = "../mid" }
gen = { path = "../gen" }
gen2 = { path = "../gen2" }
mac = { path = "../mac" }
paths = { path = "../paths" }
""",
    "ws/crates/app/table.txt": "table-0\n",
    "ws/crates/app/src/main.rs": """
mac::table!();
fn main() {
    println!("{} {} {} {} {} {} {}", core0::value(), core0::MORE, mid::MSG.trim(), mid::total(), gen::GEN, gen2::GEN2, TABLE);
    println!("flag={:?} dir={}", option_env!("RW_FLAG"), paths::dir());
    #[cfg(feature = "extra")]
    println!("extra");
}
""",
}

# 每个可改的文件有几个候选内容：同样的内容会反复出现，库里的旧条目才会被用上
VARIANTS = {
    "engine/core/src/lib.rs": [
        FILES["engine/core/src/lib.rs"].replace("VALUE: u32 = 0", f"VALUE: u32 = {i}") for i in range(3)
    ],
    "engine/core/src/extra/more.rs": [f'pub const MORE: &str = "more-{i}";\n' for i in range(3)],
    "data/msg.txt": [f"msg-{i}\n" for i in range(3)],
    "ws/crates/gen/input.txt": [f"gen-{i}\n" for i in range(3)],
    "ws/crates/app/table.txt": [f"table-{i}\n" for i in range(3)],
}

# 工作区在副本的 ws/ 下，core0 在工作区外的 engine/：和一个项目依赖旁边检出的另一个仓库一样
WS = "ws"

# 逐字节比对的库。过程宏 mac 不在内：macOS 把它的输出路径写进 dylib 的 install name，
# 恢复来的副本带着原副本的路径，rustc 按文件路径加载它，不受影响；它的行为由程序输出覆盖
LIBS = ["core0", "mid", "gen", "gen2"]

DETERMINISTIC_ENV = {"SOURCE_DATE_EPOCH": "0", "ZERO_AR_DATE": "1"}


def git(cwd, *args):
    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True)


def write(root, rel, text):
    path = Path(root) / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


class Checkout:
    """A checkout and how it is built: with the store, or without it."""

    def __init__(self, path, shared):
        self.path = Path(path)
        self.ws = self.path / WS
        self.shared = shared
        self.features = False
        self.flag = None

    def env(self):
        env = dict(os.environ, **DETERMINISTIC_ENV)
        env.pop("CARGO_TARGET_DIR", None)
        env["CRATESHARE"] = "1" if self.shared else "0"
        if self.flag is None:
            env.pop("RW_FLAG", None)
        else:
            env["RW_FLAG"] = self.flag
        return env

    def build_args(self, cargo):
        args = [cargo, "build", "--message-format=json-render-diagnostics"]
        if self.features:
            args += ["--features", "app/extra"]
        return args


class Walk:
    def __init__(self, args):
        self.cargo = str(Path(args.cargo).resolve())
        self.rng = random.Random(args.seed)
        self.seed = args.seed
        self.dir = Path(args.dir or tempfile.mkdtemp(prefix="crateshare-walk-"))
        self.log_path = self.dir / "walk.log"
        self.stats = {"restored": 0, "published": 0, "not published": 0}
        self.steps = args.steps
        self.n = args.checkouts
        self.fresh_checks = 0
        self.target = args.target

    def log(self, msg):
        print(msg, flush=True)
        with open(self.log_path, "a") as f:
            f.write(msg + "\n")

    def setup(self):
        origin = self.dir / "origin"
        origin.mkdir(parents=True)
        for rel, text in FILES.items():
            write(origin, rel, text)
        git(origin, "init", "-q")
        git(origin, "-c", "user.email=walk@test", "-c", "user.name=walk", "add", "-A")
        git(origin, "-c", "user.email=walk@test", "-c", "user.name=walk", "commit", "-qm", "c0")
        # 再造几个提交，切提交时内容在它们之间来回变
        for i in range(1, 4):
            while True:
                rel = self.rng.choice(sorted(VARIANTS))
                text = self.rng.choice(VARIANTS[rel])
                if (origin / rel).read_text() != text:
                    break
            write(origin, rel, text)
            git(origin, "-c", "user.email=walk@test", "-c", "user.name=walk", "commit", "-qam", f"c{i}")
        out = subprocess.run(["git", "rev-list", "HEAD"], cwd=origin, capture_output=True, text=True, check=True)
        self.commits = out.stdout.split()
        write(self.dir / "shared", ".cargo/config.toml", '[crateshare]\nstore = "store"\nbuild-scripts = ["gen", "gen2"]\n')
        self.pairs = []
        for i in range(self.n):
            pair = []
            for kind, shared in (("shared", True), ("stock", False)):
                path = self.dir / kind / f"w{i}"
                git(origin, "worktree", "add", "-q", "--detach", str(path), self.commits[-1])
                pair.append(Checkout(path, shared))
            self.pairs.append(pair)

    def build(self, c, kill_after=None):
        """Builds `c`; returns the artifacts of each package and the output."""
        if kill_after is not None:
            p = subprocess.Popen(
                c.build_args(self.cargo), cwd=c.ws, env=c.env(),
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True,
            )
            time.sleep(kill_after)
            # 已经编完退出时进程组里只剩僵尸，macOS 会拒绝发信号
            if p.poll() is None:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
            p.wait()
        report = c.ws / "target/crateshare/last-build.json"
        if report.exists():
            report.unlink()
        r = subprocess.run(c.build_args(self.cargo), cwd=c.ws, env=c.env(), capture_output=True, text=True)
        if r.returncode != 0:
            return None, r.stderr
        artifacts = {}
        for line in r.stdout.splitlines():
            msg = json.loads(line)
            if msg.get("reason") == "compiler-artifact":
                artifacts[msg["target"]["name"]] = msg["filenames"]
        if c.shared and report.exists():
            d = json.loads(report.read_text())
            self.stats["restored"] += d["restored"]
            self.stats["published"] += d["published"]
            self.stats["not published"] += sum(d["not_published"].values())
        return artifacts, r.stderr

    def run_app(self, c):
        r = subprocess.run([str(c.ws / "target" / (self.target or "") / "debug/app")], capture_output=True, text=True)
        return r.stdout.replace(str(c.path), "<checkout>")

    def apply(self, op, pair):
        """Applies `op` to both checkouts of `pair`."""
        name = op[0]
        for c in pair:
            if name == "edit":
                write(c.path, op[1], op[2])
            elif name == "edit_back_in_time":
                write(c.path, op[1], op[2])
                old = time.time() - 86_400
                os.utime(c.path / op[1], (old, old))
            elif name == "revert":
                git(c.path, "checkout", "-q", "--", ".")
            elif name == "switch":
                git(c.path, "checkout", "-q", "--", ".")
                git(c.path, "checkout", "-q", "--detach", op[1])
            elif name == "features":
                c.features = not c.features
            elif name == "flag":
                c.flag = op[1]

    def random_op(self):
        r = self.rng.random()
        if r < 0.45:
            rel = self.rng.choice(sorted(VARIANTS))
            return ("edit", rel, self.rng.choice(VARIANTS[rel]))
        if r < 0.55:
            rel = self.rng.choice(sorted(VARIANTS))
            return ("edit_back_in_time", rel, self.rng.choice(VARIANTS[rel]))
        if r < 0.65:
            return ("revert",)
        if r < 0.80:
            return ("switch", self.rng.choice(self.commits))
        if r < 0.90:
            return ("features",)
        return ("flag", self.rng.choice([None, "a", "b"]))

    def fail(self, step, what):
        self.log(f"FAIL step {step}: {what}")
        target = f" --target {self.target}" if self.target else ""
        self.log(f"reproduce: walk.py --cargo {self.cargo} --seed {self.seed} --steps {step + 1} --checkouts {self.n}{target}")
        self.log(f"files kept in {self.dir}")
        sys.exit(1)

    def check_pair(self, step, i, kill_after=None):
        shared, stock = self.pairs[i]
        got, err = self.build(shared, kill_after)
        want, err2 = self.build(stock)
        if (got is None) != (want is None):
            self.fail(step, f"w{i}: build with store {'failed' if got is None else 'passed'}, "
                            f"without {'failed' if want is None else 'passed'}\n{err}\n{err2}")
        if got is None:
            return
        a, b = self.run_app(shared), self.run_app(stock)
        if a != b:
            self.fail(step, f"w{i}: program prints\n{a}but without the store\n{b}")

    def check_fresh(self, step, i):
        shared, stock = self.pairs[i]
        # 同样的源码放进新目录、用新的库从头编：库文件必须逐字节一致
        root = self.dir / "fresh" / f"s{step}"
        write(root, ".cargo/config.toml", '[crateshare]\nstore = "store"\nbuild-scripts = ["gen", "gen2"]\n')
        fresh = root / "ws"
        shutil.copytree(shared.path, fresh, ignore=shutil.ignore_patterns("target", ".git"))
        c = Checkout(fresh, True)
        c.features, c.flag = shared.features, shared.flag
        want, err = self.build(c)
        if want is None:
            self.fail(step, f"w{i}: fresh build failed\n{err}")
        # 修改时间拨回过去时 Cargo 自己也认为不用重编：那时比不了
        if self.run_app(c) != self.run_app(stock):
            self.log(f"  w{i}: skipped the fresh comparison, Cargo itself is stale here")
            shutil.rmtree(root)
            return
        got, err = self.build(shared)
        if got is None:
            self.fail(step, f"w{i}: build failed\n{err}")
        for lib in LIBS:
            for f1, f2 in zip(sorted(got.get(lib, [])), sorted(want.get(lib, []))):
                h1 = hashlib.sha256(Path(f1).read_bytes()).hexdigest()
                h2 = hashlib.sha256(Path(f2).read_bytes()).hexdigest()
                if h1 != h2:
                    self.fail(step, f"w{i}: {Path(f1).name} differs from a fresh build ({f2})")
        r = subprocess.run(shared.build_args(self.cargo), cwd=shared.ws, env=shared.env(),
                           capture_output=True, text=True)
        if "Compiling" in r.stderr:
            self.fail(step, f"w{i}: a second build compiled again\n{r.stderr}")
        self.fresh_checks += 1
        shutil.rmtree(root)

    def run(self):
        self.setup()
        self.log(f"walk in {self.dir}: seed {self.seed}, {self.steps} steps, {self.n} checkouts")
        for i in range(self.n):
            self.check_pair(-1, i)
        for step in range(self.steps):
            kind = self.rng.random()
            if kind < 0.15:
                # 几个副本同时编，同一个单元的锁和入库会撞上
                ops = [self.random_op() for _ in range(self.n)]
                for pair, op in zip(self.pairs, ops):
                    self.apply(op, pair)
                self.log(f"step {step}: concurrent {ops}")
                threads = [threading.Thread(target=self.build, args=(p[0],)) for p in self.pairs]
                for t in threads:
                    t.start()
                for t in threads:
                    t.join()
                for i in range(self.n):
                    self.check_pair(step, i)
                continue
            i = self.rng.randrange(self.n)
            op = self.random_op()
            self.apply(op, self.pairs[i])
            kill = self.rng.uniform(0.05, 1.5) if self.rng.random() < 0.15 else None
            self.log(f"step {step}: w{i} {op}" + (f", killed after {kill:.2f}s" if kill else ""))
            self.check_pair(step, i, kill)
            if step % 5 == 4:
                self.check_fresh(step, i)
        self.log(f"PASS {self.steps} steps, {self.fresh_checks} byte comparisons with fresh builds; units restored {self.stats['restored']}, "
                 f"stored {self.stats['published']}, compiled and not stored {self.stats['not published']}")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--cargo", required=True)
    p.add_argument("--steps", type=int, default=60)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--checkouts", type=int, default=3)
    p.add_argument("--dir")
    p.add_argument("--target")
    args = p.parse_args()
    if args.target:
        os.environ["CARGO_BUILD_TARGET"] = args.target
    Walk(args).run()


if __name__ == "__main__":
    main()
