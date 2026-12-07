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
build-scripts = ["ring@0.17.14", "zstd-sys"]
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
| `cargo-rust.build-scripts` | packages whose build script runs are shared, by name or `name@version`, see below; none by default |
| `cargo rust status` | whether cargo-rust is installed, and the store used here |
| `cargo rust sources <program>` | the units linked into a program, and the checkout and commit each was built in |
| `cargo rust why` | what the last build here compiled, or ran, rather than restored, and why: the file that changed, the dependency that changed, the flags or the toolchain |
| `cargo rust usage` | the size of the store, and of each build directory using it: in all, restored from the store, incremental caches |
| `cargo-rust.max-size` | the size `cargo rust gc` keeps the store under, when what it keeps allows it |
| `cargo rust gc` | remove what the checkouts in use do not need; `-n` to see what, without removing anything; `--max <size>` for another limit |
| `cargo-rust.warm-incremental = false` | do not warm the incremental caches of restored crates, see below |
| `cargo rust clear --yes` | empty the store used here; the units checkouts restored from it are rebuilt by their next build of the same profile and target (see Limits) |

A build script runs in every checkout unless its package is listed in
`build-scripts`, by name or, to stop sharing when it is upgraded, with the
version read. A listed package's run is stored and restored like a
compiled unit. It is keyed by the script, the package, the environment
Cargo gives the script, the inherited variables a C toolchain is found and
configured by (`PATH`, `CC`, `AR`, `ARFLAGS`, `CFLAGS`, `CROSS_COMPILE`, `SDKROOT`, ... with
their `HOST_`, `TARGET_` and per-target forms), and what the C and C++
compilers the `cc` crate would pick report with `--version` (and for macOS
targets, the version and build of the SDK `SDKROOT` names, or of the
default one). When those compilers cannot be told, as for the default
compilers of MSVC and of cross targets other than Windows GNU (or of
Windows GNU when `CROSS_COMPILE` or `RUSTC_LINKER` is set), or one does
not answer, the run is not shared. The compilers are asked with the
script's environment and working directory.

A run is restored when the files and variables the script declared
(`rerun-if-changed`, `rerun-if-env-changed`, as Cargo parsed them) are
unchanged, or, when it declared none, the files of the package and their
list; a declared directory is compared by the names and contents of its
files and its empty directories. Restoring fills a directory beside
`OUT_DIR`, checks every file, then swaps it in, moving `OUT_DIR` back if
the swap fails; a restore that fails leaves `OUT_DIR` as it was, and the
script runs. Should moving it back fail too, it is kept beside, as
`out.replaced-<pid>`, the build does not try to restore that run again,
and the script runs in an empty `OUT_DIR`. List a package
only after reading its script: what it reads without declaring it (other
files, the network, other variables, programs on the system) is not
verified.

A run is not stored when its `OUT_DIR` holds links, empty directories or,
outside Windows, executables (an entry does not keep permissions); when a
regular file in `OUT_DIR` holds the bytes of the checkout's or the build
directory's path (as given, resolved, and on Windows with either
separator); or when a variable it gives rustc names an existing path
outside `OUT_DIR`, the registry and git sources, and the checkout's own
files. A path held in another form (relative, in pieces, encoded) is not
found.

Removing an entry from the store never touches a checkout's outputs, which
are copies: it only keeps other checkouts from restoring it. A build that
shares units registers its build directory in the store when it ends, with
the entries its units came from or were stored as and the volume it is on.
It marks as used the entries it restores and, when it starts, those its
build directory uses. `cargo rust gc` keeps:

- the entries of the build directories in use: those that exist on the
  volume they were registered on and built in the last week, and, for a
  month after they last built, those whose state cannot be told (a volume
  that is not mounted, another volume at the same path, an error reading
  it);
- the entries used in the last hour, which builds may be restoring.

A build directory counts as removed only when it is reported missing and
the nearest directory above it is on the volume it was registered on (on
Windows, where volumes are not numbered: when its checkout is still there).
`gc` removes the entries only removed build directories used, and those no
build directory uses that nothing used for a month; then, above the size
limit, the least recently used of the others. What it keeps is not
removed, with a warning when that alone is above the limit. Right before
removing an entry it checks again that no build holds its unit and that it
was not used meanwhile; a build that starts using it after that check
restores nothing from it and compiles instead. When a registration cannot
be read, or the store itself cannot, `gc` removes nothing, old formats
included. The registration of a removed build
directory is dropped once its entries are dealt with. One `gc` runs at a
time, holding a lock in the store directory; `-n` takes no lock and
writes nothing. Stores of older formats, never read again, are
listed, and removed only with `--old-formats`. When `cargo-rust` is
installed, a build that shared units starts `gc` in the background at its
end, once a day.

A crate restored from the store comes without its incremental cache,
which rustc ties to the paths of the checkout that made it. On Unix, when
`cargo-rust` is installed, a build that restored crates compiled
incrementally (path packages, in profiles with `incremental`) lists them
and, at its end, starts `cargo rust warm` in the background, at a lower
priority. It runs each of their rustc invocations again, unchanged:
rustc keeps the front end's results when only the output directory
differs, but generates all the code again. Each runs holding the lock
Cargo holds while it builds, with the restored outputs moved aside and
put back after, unchanged; rustc inherits that lock (a crate is skipped
when it cannot), so if `warm` is killed meanwhile, the lock is held until
the rustc it started ends too. Then the next build of that profile, which
takes the same lock, first puts every output back from the journal
`warm` wrote and removes what rustc wrote, whole or not; when an output
cannot be put back, it removes every output of the crate, which is then
compiled again, and when they cannot be removed either, the build stops
with an error naming the directory. The next `warm` does the same,
reading the journal again once it holds the lock. Crates compiled through a wrapper, or whose rustc
invocation names other files to write (`-o`, `--emit` paths, linker
arguments, `save-temps`), are not warmed. The first edit then compiles
incrementally (in a 22-crate workspace: 54 s without the cache, 6.8 s
with it). One `warm` runs at a time in a build directory and takes the
crates listed while it runs too; a crate built again meanwhile is
skipped. A build about to start in a checkout that was warmed leaves
`warm.stop` (the launcher, when it finds the build directory from the
current directory or `CARGO_TARGET_DIR`); a `warm` that started before
gives up the crate being compiled: it kills the process group of rustc
and puts the outputs back once the group is gone, or, when it cannot tell
within five seconds, leaves them to the build, which gets the lock only
when the processes holding it have ended. What is left is warmed after
that build. Only stops left after a `warm`
started count, by their time, and none are removed. It waits two seconds
before the first crate, so that a build run right after the one that
started it takes the lock first. On Windows, a `warm` killed would not
leave the lock held by its rustc, so crates are not warmed there yet. `cargo clean`
of the whole build directory does not wait for `warm`. It costs a
compilation of those crates in the background, and the space of their
caches.

`gc` then cleans the build directories registered that are still there,
so they do not grow without end either. Each build marks the directory of
every unit of its graph used, fresh or not; in each profile directory,
`gc` removes the unit directories no build used for a week (a month in
private profiles, never restored from the store), the incremental caches
rustc did not touch for two weeks, and what the old layout of Cargo left
(`deps`, `.fingerprint`, `build/<package>-<hash>`) unused for a week. A
unit removed is restored from the store, or compiled, when a build needs
it again. A profile directory is skipped while any Cargo holds it: `gc`
takes, without waiting, both the lock Cargo takes now and the one older
Cargo takes.

`cargo clean` removes the checkout's build directory only; the store is
kept, and `gc` then counts the build directory as removed.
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
- A log of restored units that cannot be read is kept, with a warning; one
  read in part is merged once and kept as `*.log.unreadable` (removed when
  it cannot be renamed). The units
  whose lines cannot be read may not be rebuilt when their store is
  emptied.
- With `-Zfine-grain-locking`, nothing is shared and units restored before
  are not removed when their store is emptied: Cargo's own fingerprints
  decide about them.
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
  checkout until `cargo rust warm` made it, unless the checkout compiled it
  before. An edit before then compiles it, and the crates depending on it,
  in full. Crates only checked (`cargo check`, `cargo clippy`) are not
  warmed, nor any crate on Windows.
- `cargo rust why` names what changed since the last build of a crate in
  this build directory; the first build of a crate here cannot tell, nor a
  build that found its key in the store but no entry whose inputs match
  (then the first input that differs is named).
