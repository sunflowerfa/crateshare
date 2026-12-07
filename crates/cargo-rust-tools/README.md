# cargo-rust

Cargo that shares compiled units between the checkouts of a project
(git worktrees, copies), so a new checkout does not compile again what
another one already compiled.

Each checkout keeps its own build directory, as with Cargo. Before running
rustc for a unit, cargo-rust looks the unit up in a store shared by the
checkouts and, when it holds a build of the unit from the same inputs,
clones the stored outputs into the build directory instead of compiling.
How a unit is keyed and verified is described in the `cargo-rust-store`
crate.

## Install

```sh
cargo build --release -p cargo -p cargo-rust-tools
target/release/cargo-rust install --from target/release
```

This moves the rustup `cargo` proxy in `$CARGO_HOME/bin` aside (it is a hard
link to rustup, so it is renamed, never written to) and puts a launcher in
its place. The launcher picks the toolchain like the proxy does
(`cargo +toolchain`, `RUSTUP_TOOLCHAIN`, `rust-toolchain.toml`) and runs
cargo-rust with that toolchain's rustc. For a rustc older than 1.95 it runs
the toolchain's own Cargo. It also turns off rustup's automatic
self-update, which would put the proxy back; `cargo rust status` tells
when that happened.

`cargo rust uninstall` puts the proxy back.

## Use

Nothing changes in projects. The store of a git repository is
`.git/cargo-rust`, shared by all its worktrees. To share between separate
clones, name a store in a `.cargo/config.toml` above them:

```toml
[cargo-rust]
store = "build-store"     # relative to the directory holding .cargo/
private-profiles = ["dist"]
build-scripts = ["ring", "zstd-sys"]
max-size = "40GB"
```

The store must be on the same volume as the build directories, where files
are cloned rather than copied; otherwise sharing is turned off with a
warning.

| | |
|---|---|
| `CARGO_RUST=0` | build without the store |
| `CARGO_RUST=stock` | run the toolchain's own Cargo |
| `cargo-rust.enabled = false` | turn sharing off in a configuration; units restored from the store are rebuilt (see Limits) |
| `cargo-rust.private-profiles` | profiles never shared, `["dist"]` by default: builds that ship do not depend on the store |
| `cargo-rust.build-scripts` | packages whose build script runs are shared, see below; none by default |
| `cargo rust status` | whether cargo-rust is installed, and the store used here |
| `cargo rust sources <program>` | the units linked into a program, and the checkout and commit each was built in |
| `cargo-rust.max-size` | the size `cargo rust gc` keeps the store under, when the checkouts in use allow it |
| `cargo rust gc` | remove what the checkouts in use do not need; `-n` to see what, `--max <size>` for another limit |
| `cargo rust clear --yes` | empty the store used here; the units checkouts restored from it are rebuilt by their next build of the same profile and target (see Limits) |

A build script runs in every checkout unless its package is listed in
`build-scripts`. A listed package's run is stored and restored like a
compiled unit: it is keyed by the script, the package, the environment
Cargo gives the script and the variables a C toolchain is found by
(`PATH`, `CC`, `CFLAGS`, `SDKROOT`, ...), and restored when the files and
variables the script declared (`rerun-if-changed`, `rerun-if-env-changed`),
or else all the files of the package, are unchanged. List a package only
after reading its script: what it reads without declaring it (other files,
the network, other variables, programs on the system) is not verified. A
run whose `OUT_DIR` names the checkout or the build directory is not
stored.

Every build registers its build directory in the store, with the entries
its units came from or were stored as. `cargo rust gc` keeps the entries of
the build directories in use: those that exist and built in the last week,
or are on a volume that is not mounted. It removes the entries only build
directories that are gone used, and, above the size limit, the least
recently used of the others; the entries in use are never removed, with a
warning when they alone are above the limit. Entries a build is storing are
skipped. Builds run it in the background once a day when `cargo-rust` is
installed.

`cargo clean` removes the checkout's build directory only; the store is
kept, and a build directory removed whole is no longer registered.
`<build-dir>/cargo-rust/last-build.json` counts the units the last
build that compiled anything restored and stored, and why the others were
not stored.

## Limits

- A unit that reads a variable naming a path of the checkout or of its
  build directory, and whose outputs hold that path, is only restored in
  the checkout that built it (`env!("CARGO_MANIFEST_DIR")` used as a
  string). A path only used while compiling, as in
  `include!(concat!(env!("OUT_DIR"), "/x.rs"))`, does not bind the unit:
  the files read through it are verified by content. A path the outputs
  hold in another form (encoded, compressed) is not found.
- Paths inside the checkout are written relative to the workspace root in
  diagnostics, panics and debug info (`--remap-path-prefix`).
- On macOS with unpacked debug info, the debug info of a restored program
  points to the objects of the checkout that built it.
- Dynamic libraries (`dylib`, `cdylib`) record their own path on macOS,
  where programs linking them look for them, so they are only restored in
  the checkout that built them. Procedural macros record it too but are
  loaded by rustc by path, so they are shared; the copy in another checkout
  names the path of the checkout that built it.
- Debug info in a directory (`.dSYM`) is not stored.
- Files a build script or a procedural macro reads without telling rustc
  are only covered when they belong to the package being compiled, and
  environment variables they read without telling rustc are not covered,
  as with Cargo, which does not rebuild when they change either.
- Build scripts of packages not listed in `build-scripts` run in every
  checkout.
- Units restored from a store that was emptied or turned off are rebuilt
  by removing their outputs before the build; outputs that cannot be
  removed are used as they are, with a warning, and removing them is
  tried again by later builds.
- Path packages are hashed relative to the checkout root, found from the
  workspace, the path dependencies its members declare and the packages
  resolved. A path package reached only through a dependency that `-p`
  leaves out can move the root, and give units other names.
- On Windows the store and the build directory are taken to be on the same
  volume when they are under the same drive or share; volumes mounted in
  folders are not told apart.
- A crate restored from the store has no incremental cache in this
  checkout, unless the checkout compiled it before: rustc ties the cache
  to the checkout's paths. The first edit
  after restoring compiles it, and the crates depending on it, in full;
  later edits are incremental as usual. Counting from a new checkout, the
  first edited build still comes sooner than with Cargo, which compiles
  everything first.
