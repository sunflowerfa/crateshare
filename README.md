<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/readme/hero-en-dark.svg">
    <img alt="crateshare: build each crate once, restore it in every checkout. What it adds to Cargo: a shared unit store, zero-copy restores as file clones, verification by content, build scripts that run once, shared incremental caches, check and clippy reusing build, one compile per unit across parallel agents, and a self-cleaning store." src=".github/readme/hero-en-light.svg" width="100%">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/sunflowerfa/crateshare/releases"><img alt="Release" src="https://img.shields.io/github/v/release/sunflowerfa/crateshare?style=flat-square&color=2563eb&label=release"></a>
  <a href="#license"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-2563eb?style=flat-square"></a>
  <img alt="Platforms: macOS, Linux, Windows" src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-2563eb?style=flat-square">
  <img alt="Rust 1.95 or later" src="https://img.shields.io/badge/rust-1.95%2B-2563eb?style=flat-square">
  <a href="https://github.com/sunflowerfa/crateshare/actions/workflows/crateshare-tests.yml"><img alt="Tests" src="https://img.shields.io/github/actions/workflow/status/sunflowerfa/crateshare/crateshare-tests.yml?branch=main&style=flat-square&label=tests"></a>
</p>

<p align="center">
  <b>English</b> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.ja.md">日本語</a>
</p>

Git worktrees, clones, the copies a team of coding agents works in: with
Cargo, each of them builds everything from scratch and keeps its own copy of
every artifact. **crateshare** keeps one store of built units for all of
them. A checkout compiles only what no other checkout compiled from the same
inputs, and restores the rest as file clones that take no space of their own
(APFS, Btrfs, XFS). Projects need no changes.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/stats-en-dark.svg">
  <img alt="New checkout, first build: 1.1 s instead of 79.8 s. Disk for five worktrees: 7.7 GB instead of 43.1 GB. Undo an edit: 0.3 s instead of 15.5 s." src=".github/readme/stats-en-light.svg" width="100%">
</picture>

> [!NOTE]
> crateshare is an independently maintained fork of
> [Cargo](https://github.com/rust-lang/cargo). It is not an official Rust
> project and is not affiliated with the Rust Project or the Cargo team. It
> follows every stable release of Cargo, and everything Cargo does stays as
> it is.

## Quick start

macOS on Apple silicon (for Linux use `x86_64-unknown-linux-gnu`; Windows and
every release are on the [releases page](https://github.com/sunflowerfa/crateshare/releases)):

```sh
tag=v1.100.0-cs.1 target=aarch64-apple-darwin
curl -LO https://github.com/sunflowerfa/crateshare/releases/download/$tag/crateshare-$tag-$target.tar.gz
tar xzf crateshare-$tag-$target.tar.gz
crateshare-$tag-$target/cargo-crateshare install --from crateshare-$tag-$target
```

That is all. `cargo build`, `cargo test` and the rest now go through
crateshare in every project, and `cargo crateshare status` shows the store
in use. `cargo crateshare uninstall` puts the rustup `cargo` back.

## Platforms

| | macOS | Linux | Windows |
|---|---|---|---|
| Release | arm64 | x86_64 | x86_64 |
| Restores take no extra disk on | APFS | Btrfs, XFS; full copies on ext4 | full copies on NTFS; ReFS not tried |
| Shared incremental caches | yes | yes | yes |
| Background warming | yes | yes | yes |
| Tests | Cargo's test suite and crateshare's | the same, in CI | crateshare's, in CI |
| Measured | the benchmarks below | not yet | not yet |

On Windows, and on Linux without Btrfs or XFS, a new checkout still restores
instead of compiling, but each restore is a full copy: it saves time, not
disk.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/flow-en-dark.svg">
  <img alt="Checkouts run cargo build through crateshare, which keys each unit by its inputs, restores it from the shared store when found and verified, or compiles and stores it." src=".github/readme/flow-en-light.svg" width="100%">
</picture>

Before running rustc for a unit, crateshare keys it by its rustc invocation
with the checkout's paths taken out, the content of its sources and of the
artifacts of its dependencies, its environment and the toolchain. When the
store holds a build with that key, it checks every input rustc reported for
that build against this checkout, clones the outputs in, checking each
against its hash, and replays rustc's messages. Otherwise it compiles, and
stores the result if no input changed while compiling. Paths are written
relative (`--remap-path-prefix`, and `-ffile-prefix-map` for C compiled by
build scripts); a unit whose outputs still name its checkout is only
restored there. The store and its keys are in
[crates/crateshare-store](crates/crateshare-store).

## What it optimizes

| | What you get | Default |
|---|---|---|
| **Shared unit store** | A new worktree of a commit built elsewhere restores instead of compiling | on |
| **Shared build script runs** | Build scripts, and the C code they compile, run once, not once per checkout | on for registry and git packages; your packages when listed |
| **Shared incremental caches** | The first edit in a new worktree compiles incrementally | on (`fast-dev`), rustc 1.100+ |
| **Background warming** | Where caches cannot be shared, a restored crate gets its own cache in the background | when caches are not shared |
| **Undo, and going back to a branch** | Restores the versions other checkouts still use | on |
| **`check` / `clippy` / `doc` reuse `build`** | Dependencies already built are not checked again | on |
| **One store for all projects** | A dependency is built once for every project on the volume | on |
| **Concurrent builds compile once** | When two checkouts need a unit at once, one compiles it, the other restores it | on |
| **One build of a crate for every `-p`** | Testing one package, then another, does not compile what they share twice | off; `unify-features = true` |
| **Lean debug info** | Smaller `dev` builds: line tables for your crates, none for dependencies | on (`fast-dev`), `dev` only |
| **No duplicate metadata** | A `.rlib` no longer carries a second copy of its `.rmeta` | on (`fast-dev`), `dev` only |
| **Cranelift** | Faster code generation for your crates on nightly | on (`fast-dev`) when installed |
| **Automatic cleaning** | The store stays under 50 GiB, and gives way when the disk runs low | on |

<details>
<summary><b>What each one does, and how to turn it off</b></summary>

<br>

Every switch goes in `[crateshare]` of a `.cargo/config.toml`.

| Optimization | What it does | Measured | Switch |
|---|---|---|---|
| **Shared unit store** | Keys each unit by its inputs (sources, the artifacts of its dependencies, flags, environment, toolchain), stores the outputs once and clones them into every checkout that needs them | A new worktree of a commit built elsewhere: 90 s → 10–17 s. Five worktrees: 43.1 GB → 7.7–17.1 GB | `enabled = false`, or `CRATESHARE=0` for one command |
| **Shared build script runs** | Stores what a build script printed and wrote to `OUT_DIR`, the C code it compiled included | Dependencies' build scripts run once | `build-scripts` (your packages), `unshared-build-scripts` |
| **Shared incremental caches** | Checkouts compile workspace crates against rustc incremental caches kept in the store, instead of each starting its own | First edit in a fresh worktree: 13.7 s instead of 43.8 s | `share-incremental` |
| **Background warming** | Where incremental caches are not shared, compiles the restored crates again in the background, at low priority, so the checkout gets its own cache | First edit after warming: 54 s → 6.8 s in a 22-crate workspace | `warm-incremental = false` |
| **Undo and going back to a branch** | Restores the versions other checkouts still use; `keep-for-undo` also keeps this checkout's previous builds | Undoing two edits: 12.0 s → 3.2 s; 1.2 s with `keep-for-undo`, for about 3.5 GB more | `keep-for-undo = true` |
| **`check`, `clippy`, `doc` reuse `build`** | Third-party libraries already built by `cargo build` serve `cargo check`, `cargo clippy`, `cargo doc` and rust-analyzer; a library whose entry does not match is checked once and that check is stored | Dependencies are not checked a second time | `check-reuse-build = false` |
| **One store for all projects** | Every project on the volume of `$CARGO_HOME` shares `$CARGO_HOME/crateshare/store` | A dependency built with the same flags is built once | `store = "<path>"` |
| **Concurrent builds compile once** | When several checkouts need the same unit at the same time, one compiles it and the others restore it | Agents building in parallel do not compile a unit twice | — |
| **One build of a crate for every `-p`** | Builds of tests, examples and benches unify features across the whole workspace, so `-p a` and `-p b` use the same build of a crate below both. Builds without them (`--bins`), builds given feature flags and private profiles keep the features of what they select | An edit, then five commands testing or building different packages, in a 50-package workspace: 20.3 s → 16.1 s | `unify-features = true`, off by default |
| **Lean debug info** | In `dev` profiles: line tables for workspace members, no debug info for dependencies; an explicit `debug` setting wins | Less to write, link and store | `lean-dev` |
| **No duplicate metadata** | In `dev` profiles, a `.rlib` no longer embeds a second copy of its `.rmeta` | Less disk and I/O for every library | `no-embed-metadata` |
| **Cranelift** | On nightly with `rustc-codegen-cranelift-preview` installed, workspace members in `dev` profiles compile with Cranelift; dependencies stay on LLVM | Faster code generation | `cranelift` |
| **Parallel front end** | Gives rustc `-Zthreads=N`; outputs may then differ from run to run, which lowers cache hits | Can speed up large crates | `parallel-frontend`, off by default |
| **Automatic cleaning** | Removes the versions edits went through right after the build; caps the store at 50 GiB; when the disk runs low, evicts what idle checkouts use; trims build directories and empties those of checkouts that have not built for a while; removes stores of older formats; removes the object files rustc leaves beside libraries on macOS | Six worktrees after all the benchmark steps: 16.2 GB, 10.2 GB once cleaned; Cargo 51.6 GB | `max-size`, `max-unused`, `max-idle` |

`fast-dev = false` turns off the four options it groups (shared incremental
caches, lean debug info, no duplicate metadata, Cranelift) and keeps only
stable rustc options and your profiles' debug info. Release builds that ship
(`dist` by default, `private-profiles`) never read from or write to the
store.

</details>

## Benchmarks

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/readme/bench-en-dark.svg">
  <img alt="nsh, five fresh worktrees of the same commit: building all five takes 122.3 s instead of 449.8 s, they take 7.7 GB instead of 43.1 GB, and undoing two edits takes 3.2 s instead of 12.0 s." src=".github/readme/bench-en-light.svg" width="100%">
</picture>

### A larger workspace, current code

A workspace of 50 packages and 354 dependencies, built with a `release`
profile that keeps incremental compilation on, so `lean-dev` and
`no-embed-metadata` (which only apply to `dev`) are not in play. The same
machine, the current code with its defaults against stock Cargo 1.100.1, the
median of three runs. The new checkouts were built once the store held the
commit and no background work was left running.

| Step | Cargo | crateshare |
|---|---:|---:|
| First build with an empty store | **79.8 s** | 87.4 s |
| A new checkout, first build | 79.8 s | **1.1 s** |
| Edit the main crate right after | **16.0 s** | 17.1 s |
| Edit it again | **15.4 s** | 15.9 s |
| Undo the edits | 15.5 s | **0.3 s** |
| New checkout and first edit, together | 95.9 s | **18.2 s** |
| `cargo clippy` of the main crate in a new checkout | 25.3 s | **25.1 s** |
| The same, once another checkout has run `cargo clippy` | 25.3 s | **17.6 s** |

The root of this workspace is below the root of the checkout, with path
dependencies beside it; the crates of the workspace share incremental caches
in such a layout too. Right after a new checkout is restored, the first edit
takes about 1 s longer than with Cargo and the second about 0.5 s; once the
checkout has been used for a while, an edit takes about 0.2 s longer (16.4 s
against 16.2 s, the median of five edits alternating between two checkouts
already built). With an empty store (the first use, or after an upgrade that
changes the keys, so that no entry matches) there is nothing to restore: the
first checkout builds everything and stores it, and every checkout from the
second on restores everything (three new checkouts in turn on an empty store,
median of three rounds: 87.9 s, 1.6 s and 1.2 s).

<details>
<summary><b>The nsh benchmark, step by step</b></summary>

<br>

Measured on [nsh](https://github.com/longbridge/nsh) (commit `33b1b50`): a
dev build of `nsh-cli`, 762 units. An Apple M4 Pro with 14 cores and 48 GB,
Rust 1.100.0 for all, each setup with its own Cargo home, one run each, on
the same machine. Disk is the free space the volume lost, so clones count
once. The runs used an earlier development build; since then, checkouts use
the shared incremental caches in the store directly instead of copies of
them, and `fast-dev` became the default; this benchmark has not been run
again.

- **stable only**: stable rustc options and the profile's own debug info, as
  with `fast-dev = false`.
- **shared + lean**: `share-incremental` and lean debug info, both on by
  default now.

Five fresh worktrees of the same commit, built one after another:

| Worktree | Cargo | crateshare, stable only | crateshare, shared + lean |
|---|---:|---:|---:|
| 1 | 90.5 s | 81.0 s | 83.2 s |
| 2 | 90.1 s | 16.5 s | 9.9 s |
| 3 | 90.0 s | 17.3 s | 9.7 s |
| 4 | 89.7 s | 17.8 s | 9.7 s |
| 5 | 89.5 s | 19.5 s | 9.8 s |
| **Total** | **449.8 s** | **152.1 s** | **122.3 s** |
| **Disk** | **43.1 GB** | **17.1 GB** | **7.7 GB** |

Then, working in them (edits are the median of three runs):

| Step | Cargo | crateshare, stable only | crateshare, shared + lean |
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

Where the numbers come from:

- **Later worktrees.** crateshare restores the 761 other units, build script
  runs and the C code they compile included. `nsh-cli` embeds its own path
  (`env!("CARGO_MANIFEST_DIR")`), so every worktree compiles it, with both
  Cargo and crateshare. A project whose crates do not embed their own path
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
- **Two worktrees at once** each build in their own `target`. When both
  need the same unit, one compiles it and the other restores it.
- **Disk.** Every version of a unit is stored once and cloned into each
  checkout that uses it. The cleaned figure for "shared + lean" is after
  `cargo crateshare gc` took back the incremental caches idle for ten
  minutes.

The script is [bench/worktrees.sh](crates/crateshare-tools/bench/worktrees.sh)
and its results are in
[bench/results/bench.txt](crates/crateshare-tools/bench/results/bench.txt).

</details>

## Compared with Cargo

| | Cargo | crateshare |
|---|---|---|
| A new worktree of a commit built elsewhere | builds everything | restores it; compiles what embeds its own path |
| Your crates | built per worktree | shared, crates with a build script too |
| Build scripts of dependencies | run in each `target` | run once; each restore checks what they read |
| Build scripts of your crates | run in each `target` | shared for the packages you list |
| Dependencies across projects | not shared | shared by every project on the same volume |
| `check` / `clippy` / `doc` | build their own dependencies | reuse build dependencies; when an entry does not verify, check the library once and store that check |
| Where builds go | `./target` | where Cargo puts them; the store on their volume |
| Reuse decided by | file times | the content of every input rustc and build scripts report, checked again on each restore (256-bit BLAKE3) |
| Incremental cache in a new worktree | built by the first edit | shared (`RUSTC_BOOTSTRAP` for the crate compiled, feature gates closed); warmed in the background where it cannot be |
| Debug info of dev builds | your profile | reduced; `fast-dev = false` keeps your profile |
| Undo an edit | compiles again | compiles what embeds its own path; `keep-for-undo` restores that too |
| Object files rustc leaves on macOS | pile up | removed beside libraries; beside programs, all but the last compilation's |
| Cleaning | none | automatic, capped at 50 GiB, with low-disk protection; keeps what active checkouts use |
| Concurrent builds | each compiles everything | one compiles a unit, the others restore it |
| What was compiled, and why | — | `cargo crateshare why` |
| Space taken by each checkout | — | `cargo crateshare usage` |
| Updates | rustup | daily, from this repository's releases, SSH-signed; can be pinned or turned off |
| Upstream | — | follows each stable release of Cargo, with Cargo's test suite as the gate |

## Commands

| | |
|---|---|
| `cargo crateshare status` | the release installed, the guard, and the store used here |
| `cargo crateshare why` | what the last build compiled instead of restoring, and why |
| `cargo crateshare usage` | the size of the store and of each checkout using it |
| `cargo crateshare sources <program>` | where the units linked into a program were built |
| `cargo crateshare gc` | clean the store now (it also runs by itself); `-n` shows what it would remove |
| `cargo crateshare update` | install the latest release once its signature checks |
| `cargo crateshare uninstall` | remove crateshare and put the rustup `cargo` back |
| `CRATESHARE=0 cargo …` | build without the store |
| `CRATESHARE=stock cargo …` | run the toolchain's own Cargo |

On the volume of `$CARGO_HOME`, every project shares
`$CARGO_HOME/crateshare/store`; on another volume a git repository uses
`.git/crateshare`. To share between several repositories on another volume,
name a store in a `.cargo/config.toml` above them:

```toml
[crateshare]
store = "/path/on/the/same/volume"
build-scripts = ["my-sys"]   # your packages whose build script runs are shared
max-size = "40GB"            # cap of the store, 50 GiB by default
```

Every option, the rules for build scripts, cleaning and incremental caches,
and the full list of limits are in
[crates/crateshare-tools/README.md](crates/crateshare-tools/README.md).

<details>
<summary><b>What <code>install</code> changes, updates, and checking a release by hand</b></summary>

<br>

`install` moves the rustup `cargo` proxy aside (it renames it: the proxy is
rustup itself) and puts a launcher in its place. The launcher picks the
toolchain as rustup does (`cargo +toolchain`, `RUSTUP_TOOLCHAIN`,
`rust-toolchain.toml`) and runs crateshare with that toolchain's rustc;
toolchains older than Rust 1.95 run their own Cargo. Since `rustup self
update` would put its proxy back, `install` turns rustup's self-update off
and, on macOS and Linux, installs a guard (a LaunchAgent or a systemd user
path unit, triggered when `$CARGO_HOME/bin` changes; `--no-guard` skips it)
that puts the launcher back. A release names itself in `cargo -V`:
`cargo 1.100.0 (…) (crateshare v1.100.0-cs.1)`.

`cargo crateshare update` installs the latest release once its SSH signature
and checksums verify; crateshare checks the signature itself, without OpenSSH. crateshare also checks once a day by itself, in the
background. `CRATESHARE_UPDATE=0`, or in `[crateshare]` of
`$CARGO_HOME/config.toml` `update = false` or a release tag
(`update = "v1.100.0-cs.1"`), turns that off or pins it.

To check a download yourself (OpenSSH 8.1 or later; the OpenSSH 9.5p1 that
comes with Windows does not return from `-Y verify`):

```sh
tag=v1.100.0-cs.1
base=https://github.com/sunflowerfa/crateshare/releases/download/$tag
curl -LO $base/SHA256SUMS -LO $base/SHA256SUMS.sig
echo 'crateshare-release namespaces="crateshare-release" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPVqzXagof/W89iiwdnnyAG43wY1gEv2kA5bT4nXdHxM' > allowed_signers
ssh-keygen -Y verify -f allowed_signers -I crateshare-release -n crateshare-release -s SHA256SUMS.sig < SHA256SUMS
shasum -a 256 -c --ignore-missing SHA256SUMS
```

To build it from source instead:

```sh
cargo build --release -p cargo -p crateshare-tools
target/release/cargo-crateshare install --from target/release
```

</details>

### Several agents on one machine

Every build uses all cores. When several agents build at once, give each
session `CARGO_BUILD_JOBS` = cores ÷ builds at once. On a 12-core machine
with 16 GB, three concurrent clean builds of Cargo took 9.6% less time with
4 jobs each than with 12 (one run; neither side swapped).

## Following Cargo

crateshare is Cargo with its additions in files of their own; the files of
Cargo it changes differ by a few dozen lines. A scheduled workflow merges
each stable release of Cargo (`rust-1.N.0`) once it is out, runs Cargo's
test suite and crateshare's, and releases when they pass. Once a week it
tries Cargo's `master`, to see the conflicts coming. History is merged,
never rewritten.

## Limits

- A crate that embeds its own path compiles in every checkout.
- Shared incremental caches need a rustc that keeps them (1.100 does, 1.95
  does not). Otherwise a restored crate has no incremental cache in the
  checkout until background warming made one.
- Build scripts of your own packages run in every checkout unless listed in
  `build-scripts`. What a script reads without declaring it is not verified,
  so list a package only after reading its script.
- The store must be on the volume of the build directories; otherwise
  sharing is turned off with a warning.

See [all of them](crates/crateshare-tools/README.md#limits).

## License

As Cargo: MIT or Apache-2.0, see [LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE) and
[LICENSE-THIRD-PARTY](LICENSE-THIRD-PARTY). crateshare is a fork of
[rust-lang/cargo](https://github.com/rust-lang/cargo); for Cargo itself, see
[The Cargo Book](https://doc.rust-lang.org/cargo/).
