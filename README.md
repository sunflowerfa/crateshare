# cargo-rust

English · [简体中文](README.zh-CN.md) · [日本語](README.ja.md)

**Cargo that builds each crate once for all the checkouts of a project.**

cargo-rust is a fork of [Cargo](https://github.com/rust-lang/cargo),
maintained independently. It is not an official Rust project and is not
affiliated with the Rust Project or the Cargo team. It follows every stable
release of Cargo (see [Following Cargo](#following-cargo)); everything Cargo
does stays as it is, and what the fork adds is described below.

Git worktrees, clones, the copies a team of coding agents works in: with
Cargo, each of them builds everything from scratch and keeps its own copy of
every artifact. cargo-rust adds a store of built units shared by those
checkouts. A checkout compiles only what no other checkout compiled from the
same inputs; the rest is restored as clones of the stored files, which take
no space of their own (APFS, Btrfs, XFS).

Projects need no changes. Each checkout keeps its own `target` directory,
`--target-dir` and the toolchain stay as they are, and it runs on stable
Rust 1.95 or later.

![Five worktrees of the same commit: build time and disk](crates/cargo-rust-tools/bench/results/worktrees.svg)

## What it optimizes

Measured figures are from the benchmark in [Results](#results). "Default"
is what a fresh install does; every switch goes in `[cargo-rust]` of a
`.cargo/config.toml`.

| Optimization | What it does | What it gets you | Default |
|---|---|---|---|
| **Shared unit store** | Keys each unit by its inputs (sources, the artifacts of its dependencies, flags, environment, toolchain), stores the outputs once and clones them into every checkout that needs them | A new worktree of a commit built elsewhere: 90 s → 10–17 s. Five worktrees: 43.1 GB → 7.7–17.1 GB | on |
| **Shared build script runs** | Stores what a build script printed and wrote to `OUT_DIR`, the C code it compiled included | Dependencies' build scripts run once, not once per checkout | on for registry and git packages; your own packages when listed in `build-scripts` |
| **Shared incremental caches** (`share-incremental`) | Checkouts compile workspace crates against rustc incremental caches kept in the store, instead of each starting its own | First edit in a fresh worktree: 13.7 s instead of 43.8 s | on, through `fast-dev`; Unix, rustc 1.100+ |
| **Background warming** (`warm-incremental`) | Where incremental caches are not shared, compiles the restored crates again in the background, at low priority, so the checkout gets its own cache | The first edit after warming compiles incrementally: 54 s → 6.8 s in a 22-crate workspace | on when caches are not shared; not on Windows yet |
| **Undo and going back to a branch** | Restores the versions other checkouts still use; `keep-for-undo` also keeps this checkout's previous builds | Undoing two edits: 12.0 s → 3.2 s; 1.2 s with `keep-for-undo`, for about 3.5 GB more | on; `keep-for-undo` off |
| **`check`, `clippy`, `doc` reuse `build`** (`check-reuse-build`) | Third-party libraries already built by `cargo build` serve `cargo check`, `cargo clippy`, `cargo doc` and rust-analyzer | Dependencies are not checked a second time | on |
| **One store for all projects** | Every project on the volume of `$CARGO_HOME` shares `$CARGO_HOME/cargo-rust/store` | A dependency built with the same flags is built once for all projects | on |
| **Concurrent builds compile once** | When several checkouts need the same unit at the same time, one compiles it and the others restore it | Agents building in parallel do not compile the same unit several times | on |
| **Lean debug info** (`lean-dev`) | In `dev` profiles: line tables for workspace members, no debug info for dependencies; an explicit `debug` setting wins | Smaller dev builds, less to write, link and store | on, through `fast-dev`; `dev` profiles only |
| **No duplicate metadata** (`no-embed-metadata`) | In `dev` profiles, a `.rlib` no longer embeds a second copy of its `.rmeta` | Less disk and I/O for every library | on, through `fast-dev`; `dev` profiles only |
| **Cranelift** (`cranelift`) | On nightly with `rustc-codegen-cranelift-preview` installed, workspace members in `dev` profiles compile with Cranelift; dependencies stay on LLVM | Faster code generation for your own crates | on, through `fast-dev`, when available |
| **Parallel front end** (`parallel-frontend`) | Gives rustc `-Zthreads=N` | Can speed up large crates; outputs may then differ from run to run, which lowers cache hits | off |
| **Automatic cleaning** | Removes the versions edits went through right after the build; caps the store at 50 GiB; when the disk runs low, evicts what idle checkouts use; trims build directories; removes the object files rustc leaves beside libraries on macOS | Six worktrees after all the steps below: 16.2 GB, 10.2 GB once cleaned; Cargo 51.6 GB | on |

`fast-dev = false` turns off the four options it groups and keeps only
stable rustc options and your profiles' debug info. Release builds that ship
(`dist` by default, `private-profiles`) never read from or write to the store.

## Results

Measured on [nsh](https://github.com/longbridge/nsh) (commit `33b1b50`): a
dev build of `nsh-cli`, 762 units. An Apple M4 Pro with 14 cores and 48 GB,
Rust 1.100.0 for all, each setup with its own Cargo home, one run each, on
the same machine. Disk is the free space the volume lost, so clones count
once.

- **Cargo**: stock 1.100.0.
- **cargo-rust, stable only**: stable rustc options and the profile's own
  debug info, as with `fast-dev = false`.
- **cargo-rust, shared + lean**: `share-incremental` and lean debug info
  (line tables for workspace crates, none for dependencies). Both are on by
  default since `v1.100.0-cr.5`.

These runs used cargo-rust `2cd73f020`. Since then, checkouts use the shared
incremental caches in the store directly instead of copies of them, and
`fast-dev` became the default; the benchmark has not been run again.

Five fresh worktrees of the same commit, built one after another:

| Worktree | Cargo | cargo-rust, stable only | cargo-rust, shared + lean |
|---|---:|---:|---:|
| 1 | 90.5 s | 81.0 s | 83.2 s |
| 2 | 90.1 s | 16.5 s | 9.9 s |
| 3 | 90.0 s | 17.3 s | 9.7 s |
| 4 | 89.7 s | 17.8 s | 9.7 s |
| 5 | 89.5 s | 19.5 s | 9.8 s |
| **Total** | **449.8 s** | **152.1 s** | **122.3 s** |
| **Disk** | **43.1 GB** | **17.1 GB** | **7.7 GB** |

![Time to build each worktree](crates/cargo-rust-tools/bench/results/builds.svg)

Then, working in them (edits are the median of three runs):

| Step | Cargo | cargo-rust, stable only | cargo-rust, shared + lean |
|---|---:|---:|---:|
| Edit a crate (`nsh-core`) | 12.0 s | 11.2 s | 11.8 s |
| Edit it again | 11.9 s | 11.0 s | 11.6 s |
| Undo both edits | 12.0 s | 3.2 s | 3.2 s |
| Two worktrees edit it at once, both done | 19.1 s | 16.7 s | 18.4 s |
| A sixth worktree, first build | 87.7 s | 18.2 s | 10.7 s |
| Edit it right after | 11.9 s | 43.8 s | 13.7 s |
| Edit it once background work ended | 11.6 s | 10.9 s | 12.4 s |
| Build with nothing to do | 0.4 s | 0.4 s | 0.4 s |
| Disk, six worktrees, after all of it | 51.6 GB | 25.2 GB | 16.2 GB |
| The same once cleaned | 51.6 GB | 25.2 GB | 10.2 GB |

![Edit, undo, and a new worktree](crates/cargo-rust-tools/bench/results/edits.svg)

Where the numbers come from:

- **Later worktrees.** cargo-rust restores the 761 other units, build script
  runs and the C code they compile included. `nsh-cli` embeds its own path
  (`env!("CARGO_MANIFEST_DIR")`), so every worktree compiles it, with both
  Cargo and cargo-rust. A project whose crates do not embed their own path
  restores everything.
- **The first edit in a new worktree.** rustc reuses an incremental cache only
  when its command line is the one that made it, and the stable way to keep
  the checkout's path out of the outputs (`--remap-path-prefix`) names the
  checkout. With stable options only, a restored crate has no cache in a new
  worktree until background warming has made one (here about 110 s for 13
  crates); an edit before then compiles the crates it touches in full: the
  43.8 s. `share-incremental` compiles workspace crates with the unstable
  `-Zremap-cwd-prefix=.` instead, enabled through `RUSTC_BOOTSTRAP` for the
  crate being compiled only, with every feature gate kept closed
  (`-Zallow-features=`), and all checkouts share its cache. Whether rustc
  keeps such a cache is tried once per rustc: 1.100 does, 1.95 does not, and
  the stable options are used then.
- **Undo.** Restores what other checkouts still use, and compiles what only
  this one could (`nsh-cli` here). Cargo compiles everything the edits
  touched.
- **Two worktrees at once** each build in their own `target`. When both need
  the same unit, one compiles it and the other restores it.
- **Disk.** Every version of a unit is stored once and cloned into each
  checkout that uses it. The cleaned figure for "shared + lean" is after
  `cargo rust gc` took back the incremental caches idle for ten minutes.

## Compared with Cargo

| | Cargo | cargo-rust |
|---|---|---|
| A new worktree of a commit built elsewhere | builds everything | restores it; compiles what embeds its own path |
| Your crates | built per worktree | shared, crates with a build script too |
| Build scripts of dependencies | run in each `target` | run once; each restore checks what they read |
| Build scripts of your crates | run in each `target` | shared for the packages you list |
| Dependencies across projects | not shared | shared by every project on the same volume |
| `check` / `clippy` / `doc` | build their own dependencies | reuse build dependencies; fall back to a plain check when an entry does not verify |
| Where builds go | `./target` | where Cargo puts them; the store on their volume |
| Reuse decided by | file times | the content of every input rustc and build scripts report, checked again on each restore (256-bit BLAKE3) |
| Incremental cache in a new worktree | built by the first edit | shared (`RUSTC_BOOTSTRAP` for the crate compiled, feature gates closed); warmed in the background where it cannot be |
| Debug info of dev builds | your profile | reduced; `fast-dev = false` keeps your profile |
| Undo an edit | compiles again | compiles what embeds its own path; `keep-for-undo` restores that too |
| Object files rustc leaves on macOS | pile up | removed beside libraries; beside programs, all but the last compilation's |
| Cleaning | none | automatic, capped at 50 GiB, with low-disk protection; keeps what active checkouts use |
| Concurrent builds | each compiles everything | one compiles a unit, the others restore it |
| What was compiled, and why | — | `cargo rust why` |
| Space taken by each checkout | — | `cargo rust usage` |
| Updates | rustup | daily, from this repository's releases, SSH-signed; can be pinned or turned off |
| Upstream | — | follows each stable release of Cargo, with Cargo's test suite as the gate |

## Install

From a [release](https://github.com/sunflowerfa/cargo-rust/releases)
(macOS arm64, Linux x86_64, Windows x86_64), unpack the archive for your
platform and run

```sh
./cargo-rust install --from .
```

or build it:

```sh
cargo build --release -p cargo -p cargo-rust-tools
target/release/cargo-rust install --from target/release
```

`install` moves the rustup `cargo` proxy aside (it renames it: the proxy is
rustup itself) and puts a launcher in its place. The launcher picks the
toolchain as rustup does (`cargo +toolchain`, `RUSTUP_TOOLCHAIN`,
`rust-toolchain.toml`) and runs cargo-rust with that toolchain's rustc;
toolchains older than Rust 1.95 run their own Cargo. Since `rustup self
update` would put its proxy back, `install` turns rustup's self-update off
and, on macOS and Linux, installs a guard (a LaunchAgent or a systemd user
path unit, triggered when `$CARGO_HOME/bin` changes; `--no-guard` skips it)
that puts the launcher back. `cargo rust uninstall` removes the guard and
puts everything back.

`cargo rust update` installs the latest release once its SSH signature and
checksums verify. cargo-rust also checks once a day by itself, in the
background. `CARGO_RUST_UPDATE=0`, or in `[cargo-rust]` of
`$CARGO_HOME/config.toml` `update = false` or a release tag
(`update = "v1.100.0-cr.5"`), turns that off or pins it.

## Use

Nothing to change in projects. On the volume of `$CARGO_HOME`, every project
shares `$CARGO_HOME/cargo-rust/store`; on another volume a git repository
uses `.git/cargo-rust`. To share between several repositories on another
volume, name a store in a `.cargo/config.toml` above them:

```toml
[cargo-rust]
store = "/path/on/the/same/volume"
build-scripts = ["my-sys"]   # your packages whose build script runs are shared
max-size = "40GB"            # cap of the store, 50 GiB by default
```

| | |
|---|---|
| `cargo rust status` | the release installed, the guard, and the store used here |
| `cargo rust why` | what the last build compiled instead of restoring, and why |
| `cargo rust usage` | the size of the store and of each checkout using it |
| `cargo rust sources <program>` | where the units linked into a program were built |
| `cargo rust gc` | clean the store now (it also runs by itself); `-n` shows what it would remove |
| `CARGO_RUST=0 cargo …` | build without the store |
| `CARGO_RUST=stock cargo …` | run the toolchain's own Cargo |

Every option, the rules for build scripts, cleaning and incremental caches,
and the full list of limits are in
[crates/cargo-rust-tools/README.md](crates/cargo-rust-tools/README.md).

### Several agents on one machine

Every build uses all cores. When several agents build at once, give each
session `CARGO_BUILD_JOBS` = cores ÷ builds at once. On a 12-core machine
with 16 GB, three concurrent clean builds of Cargo took 9.6% less time with
4 jobs each than with 12 (one run; neither side swapped).

## How it works

Before running rustc for a unit, cargo-rust keys it by its rustc invocation
with the checkout's paths taken out, the content of its sources and of the
artifacts of its dependencies, its environment and the toolchain. When the
store holds a build with that key, it checks every input rustc reported for
that build against this checkout, clones the outputs in, checking each
against its hash, and replays rustc's messages. Otherwise it compiles, and
stores the result if no input changed while compiling. The checkout's paths
are written relative (`--remap-path-prefix`, and `-ffile-prefix-map` for C
compiled by build scripts); a unit whose outputs still name the checkout is
only restored there. Build script runs are stored the same way, with what
they printed and wrote to `OUT_DIR`. The store and its keys are in
[crates/cargo-rust-store](crates/cargo-rust-store).

## Following Cargo

cargo-rust is Cargo with its additions in files of their own; the files of
Cargo it changes differ by a few dozen lines. A scheduled workflow merges
each stable release of Cargo (`rust-1.N.0`) once it is out, runs Cargo's
test suite and cargo-rust's, and releases when they pass. Once a week it
tries Cargo's `master`, to see the conflicts coming. History is merged,
never rewritten.

## Limits

- A crate that embeds its own path compiles in every checkout.
- Shared incremental caches need Unix and a rustc that keeps them (1.100
  does, 1.95 does not). Elsewhere a restored crate has no incremental cache
  in the checkout until background warming made one, and Windows does not
  warm yet.
- Build scripts of your own packages run in every checkout unless listed in
  `build-scripts`. What a script reads without declaring it is not verified,
  so list a package only after reading its script.
- The store must be on the volume of the build directories; otherwise
  sharing is turned off with a warning.

See [all of them](crates/cargo-rust-tools/README.md#limits).

## License

As Cargo: MIT or Apache-2.0, see [LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE) and
[LICENSE-THIRD-PARTY](LICENSE-THIRD-PARTY). cargo-rust is a fork of
[rust-lang/cargo](https://github.com/rust-lang/cargo); for Cargo itself, see
[The Cargo Book](https://doc.rust-lang.org/cargo/).
