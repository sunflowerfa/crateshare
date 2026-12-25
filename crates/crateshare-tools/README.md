# crateshare

Cargo that shares compiled units between the checkouts of a project
(git worktrees, copies), so a new checkout does not compile again what
another one already compiled.

Each checkout keeps its own build directory, as with Cargo. Before running
rustc for a unit, crateshare looks the unit up in a store shared by the
checkouts and, when it holds a build of the unit from the same inputs,
clones the stored outputs into the build directory instead of compiling.
How a unit is keyed and verified is described in the `crateshare-store`
crate.

## Install

```sh
cargo build --release -p cargo -p crateshare-tools
target/release/cargo-crateshare install --from target/release
```

This moves the rustup `cargo` proxy in `$CARGO_HOME/bin` aside (it is a hard
link to rustup, so it is renamed, never written to) and puts a launcher in
its place. The launcher picks the toolchain like the proxy does
(`cargo +toolchain`, `RUSTUP_TOOLCHAIN`, `rust-toolchain.toml`) and runs
crateshare with that toolchain's rustc. For a rustc older than 1.95 it runs
the toolchain's own Cargo. It also turns off rustup's automatic
self-update, which would put the proxy back, and on macOS/Linux installs an OS
watcher guard (`LaunchAgent` / `systemd --user` path unit; pass `--no-guard`
or set `CRATESHARE_NO_GUARD=1` to skip) that automatically restores the
launcher if `rustup self update` replaces `$CARGO_HOME/bin/cargo`; `cargo crateshare
status` reports both installation and guard state.

`cargo crateshare uninstall` removes the guard and puts the proxy back.

## Update

`cargo crateshare update` installs the latest release of crateshare, and
`cargo crateshare update <release>` a given one; `--check` only tells. A release
is a set of archives, one per platform, with `SHA256SUMS` listing their
digests and `SHA256SUMS.sig`, an SSH signature of that list made with the
release key built into crateshare. The archive is installed only when the
signature checks (crateshare checks it itself, on every platform, without
`ssh-keygen`) and its digest is the one listed. It is installed by
the new release's own `cargo-crateshare install`, renaming each program into
place, so builds running meanwhile keep the programs they started with.
Releases are fetched from the GitHub API, with a token when one is set
(`CRATESHARE_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN`, or `gh auth token`).

A release installed this way checks once a day by itself: the launcher
starts `cargo crateshare update --auto` in the background, which reads
`crateshare.update` in `$CARGO_HOME/config.toml`:

```toml
[crateshare]
update = "v1.100.0-cs.1"   # stay on this release; false: never update; default "latest"
```

It does nothing in CI (`CI` set), with `CRATESHARE_UPDATE=0`, or for a
build from source. Its last result is in `$CARGO_HOME/crateshare/update.log`.

## Use

Nothing changes in projects. When `[crateshare] store` is not configured,
crateshare defaults to `$CARGO_HOME/crateshare/store` whenever it resides on
the same volume as the build directory (sharing compiled dependencies across
all projects on that volume out of the box), and falls back to the repository's
common `.git/crateshare` directory on external volumes. To share across
separate repositories on another volume, name a store in a `.cargo/config.toml`
above them:

```toml
[crateshare]
store = "build-store"     # relative to the directory holding .cargo/
private-profiles = ["dist"]
build-scripts = ["my-sys"]        # path packages whose build script runs are shared
unshared-build-scripts = ["cxx"]  # packages whose runs are never shared
max-size = "40GB"
max-unused = "10GB"
max-idle = "7d"
```

The store must be on the same volume as the build directories, where files
are cloned rather than copied; otherwise sharing is turned off with a
warning.

| | |
|---|---|
| `CRATESHARE=0` | build without the store |
| `CRATESHARE=stock` | run the toolchain's own Cargo |
| `crateshare.enabled = false` | turn sharing off in a configuration; units restored from the store are rebuilt (see Limits) |
| `crateshare.private-profiles` | profiles never shared, `["dist"]` by default: builds that ship do not depend on the store |
| `crateshare.build-scripts` | path packages whose build script runs are shared, by name or `name@version`, see below; none by default |
| `crateshare.unshared-build-scripts` | packages whose build script runs are never shared, by name or `name@version`; `["*"]` for all |
| `cargo crateshare status` | the release installed, whether crateshare is installed, and the store used here: its units, their size, which `max-size` limits, and that of the shared incremental caches |
| `cargo crateshare sources <program>` | the units linked into a program, and the checkout and commit each was built in |
| `cargo crateshare why` | what the last build here compiled, or ran, rather than restored, and why: the file that changed, the dependency that changed, the flags or the toolchain; and the units whose output holds a path inside the checkout, so that no other checkout can restore them, with the variable it came from |
| `cargo crateshare usage` | the size of the store, and of each build directory using it: in all, restored from the store, incremental caches |
| `crateshare.max-size` | the size `cargo crateshare gc` keeps the store's `units/` entries under (default `50 GiB`; `"none"` or `"unlimited"` disables the cap); under low disk space (`< min(5%, 20 GiB)` free, via `statvfs` or `GetDiskFreeSpaceExW`), `gc` also evicts entries from checkouts idle for more than 6 hours until actual free space recovers |
| `crateshare.max-unused` | what the entries no build directory uses may take, which decides whether going back to a branch built days ago still restores; by default one eighth of what the build directories use, at least 256 MiB |
| `crateshare.max-idle` | how long a build directory may go without building before `cargo crateshare gc` empties it of what Cargo built in it (the unit and incremental directories, and the programs and libraries Cargo put at the top of each profile directory and in `examples/`, wherever the profile directory is: `release`, `<target>/release`); what a test wrote there and what Cargo holds a lock on is left alone, and a later build restores the units from the store or compiles them. A time like `24h`, `7d`, `1w`; `"none"` turns it off; a month by default |
| `crateshare.deny-checkout-paths = true` | fail a build that compiles or restores a unit whose output holds a path inside its checkout (see Limits), naming the unit and the variable; by default the build prints one warning line and `cargo crateshare why` lists them |
| `crateshare.allowed-checkout-paths` | the packages, by name or `name@version`, that may hold such a path (a test that reads its `CARGO_TARGET_TMPDIR`, for one) |
| `cargo crateshare gc` | remove what the checkouts in use do not need; `-n` to see what, without removing anything; `--max <size\|none>` for another limit; `--old-formats` to remove the stores of older formats at once |
| `crateshare.warm-incremental = false` | do not warm the incremental caches of restored crates (used when `share-incremental` is off), see below |
| `crateshare.share-incremental` | share incremental caches directly in the store across checkouts (with automatic cache reset and single retry on compiler ICE / corrupt session), through unstable rustc options, see below; on by default via `fast-dev` |
| `crateshare.fast-dev` | one-stop switch enabling `share-incremental`, `no-embed-metadata` (for `dev`-root profiles only; `release` and private profiles such as `dist` keep stock behavior), `lean-dev`, and (on nightly with Cranelift installed, for workspace members without LTO/coverage) `cranelift`, unless individually overridden; on by default (`fast-dev = false` restores stock debuginfo and strictly stable options) |
| `crateshare.check-reuse-build` | reuse confirmed `cargo build` artifacts for `rlib`-only third-party (non-path) dependencies during `cargo check`, `cargo clippy`, `cargo doc`, and `rust-analyzer` when a matching `Build` entry already exists in the store; cold checks (including `cdylib`/`dylib`/`staticlib`, `#[link(kind = "static")]` without native libs, and forced rebuilds such as `cargo fix`) stay in `Check` mode, and any execution-time full-key miss, verification failure, or unshared fallback downgrades in place back to metadata-only `Check` independent of sharing session setup (a downgraded library is keyed again as a plain check: restored from, and stored in, the store like any other check, and not checked again while nothing it depends on changes; it has no `.rlib`, so a later `cargo build` builds it); on by default (`check-reuse-build = false` or `CRATESHARE_CHECK_REUSE_BUILD=0` turns it off) |
| `crateshare.no-embed-metadata` | avoid embedding `.rmeta` inside `.rlib` (`-Zembed-metadata=no`, saving ~30% disk and I/O; works on stable rustc 1.95+ via per-crate `RUSTC_BOOTSTRAP` with `-Zallow-features=`, skipped on private profiles such as `dist`, when `RUSTC_BOOTSTRAP` is configured in process/manifest/`[env]`, when user `-Z`/`@argfile` flags are present, or when `RUSTC_WORKSPACE_WRAPPER` wraps a member unit needing it—for example when a workspace proc-macro depends on a normal workspace library during `cargo clippy`); on by default for `dev`-root profiles via `fast-dev` |
| `crateshare.parallel-frontend` | opt-in parallel frontend (`-Zthreads=N`, `true` for `min(cores, 8)`, `false`/`1` for off, or an integer count; only affects units actually compiled while a sharing session is active and does not invalidate fresh units; note: rustc's parallel frontend can emit non-deterministic `.rmeta`/`.rlib` bytes that reduce cross-checkout cache hits); off by default |
| `crateshare.lean-dev` | reduced debug info in `dev`-root profiles (`line-tables-only` for workspace members, none for dependencies; explicit `debug` settings still win); on by default via `fast-dev` |
| `crateshare.cranelift` | use Cranelift backend for workspace members on the host target in `dev`-root profiles on nightly rustc when `rustc-codegen-cranelift-preview` is installed and no LTO/bitcode/coverage flags conflict (dependencies stay on LLVM); on by default via `fast-dev` |
| `crateshare.keep-for-undo = true` | keep, for each checkout, the build before its last edit and before its current run of edits, so that undoing edits restores even what only that checkout can use (a crate that embeds its own path, the program): seconds an undo, for the disk of those builds; off by default |
| `crateshare.unify-features = true` | unify features across the whole workspace in builds with dev units (tests, examples, benches), as Cargo's unstable `resolver.feature-unification = "workspace"` does, so that `-p a` and `-p b` do not each compile a crate below both; builds without dev units (`--bins`, `--lib`), builds given `--features`, `--all-features` or `--no-default-features`, and private profiles keep the features of what they select, as does `cargo tree`; a package that only builds with a feature another member enables passes its tests this way, so also build it alone, or what ships, before a release; off by default |
| `cargo crateshare update` | install the latest signed release, see [Update](#update) |
| `cargo crateshare clear --yes` | empty the store used here (resolving workspace/build directory via `cargo metadata --no-deps` and Cargo's `.cargo/config` precedence, and falling back to the workspace root's common git directory only when it is on the same volume as the build directory; requires `--store` when Cargo config uses `include` or when falling back to an external-volume git store without a resolvable workspace root—`--build-dir` can only substitute when targeting a same-volume `$CARGO_HOME` store); the units checkouts restored from it are rebuilt by their next build of the same profile and target (see Limits) |

On macOS, rustc leaves the object files of each compilation beside what it
compiled, named after the compilation, so they pile up with every edit
(tens of thousands of files in a crate edited for a day). Programs linked with a
library read the copies inside it, so a build removes those beside a
library once it compiled it; the debug info of a program, a test or a
dynamic library names those of its last compilation, so only older ones
go. `gc` removes those a build left beside the libraries before.

The build script runs of registry and git packages are shared, unless the
package is listed in `unshared-build-scripts`: such a package never
changes, and Cargo itself runs its script again only when what the script
declared changed. A path package's build script runs in every checkout
unless the package is listed in `build-scripts`, by name or, to stop
sharing when it is upgraded, with the version read. A shared run is stored
and restored like a compiled unit. It is keyed by the script, the package, the environment
Cargo gives the script, the inherited variables a C toolchain is found and
configured by (`CC`, `AR`, `ARFLAGS`, `CFLAGS`, `CROSS_COMPILE`, `SDKROOT`, ... with
their `HOST_`, `TARGET_` and per-target forms), where `PATH` finds the programs
build scripts commonly run (`cc`, `ar`, `make`, `cmake`, `pkg-config`, `python3`,
...; other differences in `PATH`, such as the directories a terminal or an
agent adds, do not matter; on Windows, `PATH` as it is), and what the C and C++
compilers the `cc` crate would pick report with `--version` (for MSVC,
the `cl.exe` it finds, by its path, which names the version of the tools,
and the `INCLUDE` and `LIB` naming the Windows SDK; for macOS targets, the
version and build of the SDK `SDKROOT` names, or of the default one). A
compiler that is not installed counts as such: the run is shared, and
runs again once one is. When those compilers cannot be told, as for the
default compilers of cross targets other than Windows GNU (or, on hosts
other than Windows, of Windows GNU when `CROSS_COMPILE` or `RUSTC_LINKER`
is set), or one does not answer, the run is not shared. The compilers are
asked with the script's environment and working directory.

A run is restored when the files and variables the script declared
(`rerun-if-changed`, `rerun-if-env-changed`, as Cargo parsed them) are
unchanged, or, when it declared none, the files of the package and their
list (a registry or git package, which does not change, is not compared);
a declared directory is compared by the names and contents of its files
and its empty directories. It is not restored when a path it printed outside
the checkout and build directory is gone, as after a system library was
upgraded: the script runs again and looks again. Only a
`rustc-link-search` directory, and the value of other instructions and
metadata (which other build scripts read) that is a whole absolute path,
are looked at; a path inside a longer value is not. Restoring fills a directory beside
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
found. So that objects compiled from files in `OUT_DIR` do not name the
checkout, a shared run gives the C and C++ compilers the `cc` crate picks
`-ffile-prefix-map`, mapping the checkout as rustc's `--remap-path-prefix`
does, when they take it (tried once on an empty file): appended to each of
`CFLAGS_<target>`, `CFLAGS_<target with _>`, `HOST_CFLAGS` or
`TARGET_CFLAGS`, and `CFLAGS` that is set, else set as
`CFLAGS_<target with _>`, which only `cc` reads; the same for `CXXFLAGS`.
Only debug info and `__FILE__` change: a debugger does not find those C
files. A script that fails with it runs again
without it, in an emptied `OUT_DIR` (when `OUT_DIR` cannot be emptied, the
first failure is reported), and what the failed run printed is dropped;
that run is not stored. It is not added when a path holds spaces. A script that writes
outside `OUT_DIR` (links it makes in the build directory) is not restored
whole: list its package in `unshared-build-scripts`.

Removing an entry from the store never touches a checkout's outputs, which
are copies: it only keeps other checkouts from restoring it. A build that
shares units registers its build directory in the store when it ends, with
the entries its units came from or were stored as and the volume it is on.
It marks as used the entries it restores and, when it starts, those its
build directory uses. `cargo crateshare gc` keeps:

- the entries of the build directories in use: those that exist on the
  volume they were registered on and built in the last week, or within
  `crateshare.max-idle` when that is shorter (`gc` empties them after it),
  and, for a month after they last built, those whose state cannot be told (a volume
  that is not mounted, another volume at the same path, an error reading
  it);
- the entries stored or restored in the last ten minutes, which builds may
  be restoring, except the versions edits went through (below);
- with `keep-for-undo`, the entries each build directory in use used
  before its last change (the build before an edit), and before the run of
  changes it is in (changes less than an hour apart; kept until an hour
  after the last), so that undoing an edit, or all of them, restores them;
  without it, undoing restores what other checkouts use and compiles the
  rest;
- the entries no build directory uses, up to `max-unused`: above it,
  programs go first (linking one again takes seconds, and they are the
  largest), then the least recently used. They make switching back to a
  branch built before fast. Those only the checkout that built them can
  restore (they name its path) are not kept.

A build directory's registration also lists the entries it stopped using
(neither used, nor used before its last change or its run of changes, any
more) and when. The
versions edits went through are those it stopped using within an hour of
their build, or that only it could restore: `gc` removes them once no
build directory uses them, without waiting ten minutes, unless restored
since. A build that stopped using entries starts a `gc` of the store alone
at its end, at most once in five minutes (until then the request waits for a
later build) (`--after-build`; the build directories are left to the hourly
one). A `gc` leaves its request in the store (`gc-again`, or `gc-full`
for the store and the build directories) before it tries the lock: when
another holds it, that one does it once done, looking again after it lets
go of its lock; after five cleanings in a row it leaves what is asked to the next
build that uses the store (a build with nothing to do does not). An entry restored in the second it was stopped using is kept, times
being in seconds.

A build directory counts as removed only when it is reported missing and
the nearest directory above it is on the volume it was registered on, or on
the store's, which is the same one: an external disk gets another number each
time it is mounted (on Windows, where volumes are not numbered: when its
checkout is still there).
`gc` removes the entries only removed build directories used, the versions
edits went through, and those no build directory uses that nothing used for
a month, that only their checkout can restore, or above `max-unused`;
then, above the size limit, the others: programs first, then the least
recently used. What it keeps is not
removed, with a warning when that alone is above the limit. Right before
removing an entry it checks again that no build holds its unit and that it
was not used meanwhile; a build that starts using it after that check
restores nothing from it and compiles instead. When a registration cannot
be read, or the store itself cannot, `gc` removes nothing, old formats
included. The registration of a removed build
directory is dropped once its entries are dealt with. One `gc` runs at a
time, holding a lock in the store directory; `-n` takes no lock and
writes nothing. The directory of a unit left without
entries is removed once nothing changed in it for an hour. Stores of older formats, which this version never reads
(`v<N>` beside the store's current one), are removed by the hourly cleaning once nothing
wrote to them for a day (an older version still installed writes to its own with every
build, which keeps it), and at once with `--old-formats`; `-n` lists them and when they would go.
A build that stopped using entries does not remove them. When `crateshare` is
installed, a build that shared units starts `gc` in the background at its
end, once an hour, or sooner when the builds since the last one stored
more than half of `max-unused`.

A crate restored from the store comes without its incremental cache,
which rustc ties to the paths of the checkout that made it. When
`crateshare` is installed, a build that restored crates compiled
incrementally (path packages, in profiles with `incremental`) lists them
and, at its end, starts `cargo crateshare warm` in the background, at a lower
priority. It runs each of their rustc invocations again, unchanged:
rustc keeps the front end's results when only the output directory
differs, but generates all the code again. Each runs holding the lock
Cargo holds while it builds, with the restored outputs moved aside and
put back after, unchanged. The objects of the cache that the caches of
other build directories using the store hold the same (about half of a
cache; its dependency graph and query results name the checkout) are then
made clones of theirs, each compared whole before and after. On Unix rustc
inherits that lock (a crate is skipped when it cannot), so if `warm` is
killed meanwhile, the lock is held until the rustc it started ends too. On
Windows, where a lock belongs to the process that took it, `warm` puts
itself in a job object that kills every process in it when `warm` ends,
killed or not, so nothing rustc started outlives the lock (when the job
cannot be made, `warm` does nothing). Then the next build of that profile, which
takes the same lock, first puts every output back from the journal
`warm` wrote and removes what rustc wrote, whole or not, before it
forgets the crates restored from a store that is gone; when an output
cannot be put back, or it cannot tell whether one was moved aside, it
removes every output of the crate, which is then compiled again, and when
they cannot be removed either, the build stops with an error naming the
directory. A journal that cannot be read
stops the build too. The next `warm` does the same, reading the journal
again once it holds the lock. Crates compiled through a wrapper, or whose rustc
invocation names other files to write (`-o`, `--emit` paths, linker
arguments, `save-temps`), are not warmed. The first edit then compiles
incrementally (in a 22-crate workspace: 54 s without the cache, 6.8 s
with it). One `warm` runs at a time in a build directory and takes the
crates listed while it runs too; a crate built again meanwhile is
skipped. A build about to start in a checkout that was warmed leaves
`warm.stop` (the launcher, when it finds the build directory from the
current directory or `CARGO_TARGET_DIR`); a `warm` that started before
gives up the crate being compiled: it kills the process group of rustc
while rustc is not yet reaped, and puts the outputs back once every
process rustc started is gone (they alone hold a lock `warm` checks, so
no process id is relied on; on Windows, every process of its job object
but `warm` is ended, and gone when `warm` is alone in it). When rustc ends by itself, `warm` waits for
the processes it started the same way. When they are not gone five
seconds after rustc, the outputs are left to the build, which gets the
lock only when those processes have ended. What is left is warmed after
that build. Only stops left after a `warm`
started count, by their time, and none are removed. It waits two seconds
before the first crate, so that a build run right after the one that
started it takes the lock first. On Windows Cargo starts `warm` without
the terminal's console, so that a Ctrl-C there does not reach it. `cargo clean`
of the whole build directory does not wait for `warm`. It costs a
compilation of those crates in the background, and the space of their
caches.

With `crateshare.share-incremental` (on by default via `fast-dev`), workspace crates
point `-C incremental=` directly at `<store>/v5/shared-incremental/<rustc-key>/<bucket>`
instead of each checkout keeping a separate copy: a restored crate needs no
warming, and a crate compiled in every checkout (one that embeds its own path)
compiles incrementally from the first build. When rustc links an output such
as `.rmeta` from a session another checkout wrote, crateshare replaces it with
this checkout's own copy (a clone where the file system can), dated no earlier
than the start of this compilation, so the crates that depend on it are
rebuilt. rustc keeps a cache only when its
command line is the one that made it, so these crates are compiled with
`-Zremap-cwd-prefix=.` instead of `--remap-path-prefix`, and `--out-dir`
relative to the workspace root: unstable options, given through
`RUSTC_BOOTSTRAP` set to the name of the crate being compiled, with
`-Zallow-features=` so that no feature gate opens. Whether rustc keeps a cache
made in another directory this way is tried once per rustc on a small crate,
and kept in the store (`probes/`): Rust 1.100 does, 1.95 does not, and the
stable options are used then. It applies when the workspace is inside the
checkout and the build directory inside the workspace. When the workspace
lies below the checkout root, beside path packages (`../engine`), paths in
those packages' directories are not made relative: a crate whose output
names one is bound to the checkout, and the path packages themselves, which
Cargo compiles from their own directories, are warmed instead. It applies to crates compiled by rustc
itself (not through a wrapper), whose command line has no foreign `-Z` option
(alone, combined with short flags as in `-gZ`, or as `--Z`) and no argument
file (`@path`), when `RUSTC_BOOTSTRAP` is not configured in the environment or
`[env]`. Every level of the shared directory is verified to be a real directory
inside the store (symlinks are rejected and fall back to the local cache). On
a nightly rustc, which takes unstable options as they are, neither
`RUSTC_BOOTSTRAP` nor `-Zallow-features=` is given, and crates keep their
feature gates. Access to each shared incremental bucket is coordinated by the
store-level root lock `<store>/shared-incremental.lock` (outside `v5/`, so
`cargo crateshare clear` never moves it) and per-bucket lock files in
`<store>/v5/shared-incremental-locks/`: `rustc` holds shared leases inherited
by the child process via `pre_exec` on Unix; on Windows Cargo holds them until
rustc ends, and rustc is killed with Cargo by the job object Cargo puts itself
in (without that job, crates use the checkout's own caches) (units using shared incremental caches are
not queued to `cargo crateshare warm`, and newer `warm` also requires the lease as
defense in depth), while `gc`, `cargo crateshare clear`, and self-heal deletion
require an exclusive lock (`gc -n` inspects locks read-only without creating
files). If rustc
fails with an ICE or corrupted incremental session before unblocking downstream
(`.rmeta`), crateshare clears that crate's shared cache when the bucket is
idle (or retries in the checkout's private incremental directory without
touching shared caches when another build holds a lease) and retries once.
`gc` trims each bucket under the exclusive bucket lock to the directories each
crate used within a day, at most 16, and otherwise its 2 most recently used
(removing directories unused for two weeks): the library, its unit tests,
`cargo clippy` and each selection of packages enabling other features have one
each, and an edit tested by several commands uses them in turn. It also cleans any legacy `incremental-starts/` left by older
versions.

`gc` then cleans the build directories registered that are still there,
so they do not grow without end either. Each build marks the directory of
every unit of its graph used, fresh or not; in each profile directory,
`gc` removes the unit directories no build used for a week (a month in
private profiles, never restored from the store), incremental caches
beyond those each crate used within a day, at most 16, or its 2 most recently
used (or unused for two weeks, or unused for a day in checkouts that have not built for a day unless
wrapper-protected), and what the old layout of Cargo left
(`deps`, `.fingerprint`, `build/<package>-<hash>`) unused for a week; in
the unit directories it keeps, it removes the object files rustc left
beside a library (see below). Shared incremental caches in the store
(`shared-incremental/`) are trimmed the same way (per crate and
profile bucket, skipping directories locked by a running rustc). A unit removed is restored from the store,
or compiled, when a build needs it again. A profile directory is skipped while any Cargo holds it: `gc`
takes, without waiting, both the lock Cargo takes now and the one older
Cargo takes. A build directory that has not built for longer than
`crateshare.max-idle` is emptied instead, in every profile directory
(`release`, `<target>/release`, and so on): the unit directories and incremental
caches, what the old layout left, and the programs and libraries Cargo put at the
top and in `examples/`, as their dep-info files name them. Directories a test
wrote there and files nobody claims stay; so does a profile directory a build
holds. The registration is read again holding the profile's locks, so a build
that started meanwhile keeps what it has.

`cargo clean` removes the checkout's build directory only; the store is
kept, and `gc` then counts the build directory as removed.
`<build-dir>/crateshare/last-build.json` counts the units the last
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
  `cargo crateshare why` lists the units that hold one and the variable
  it came from (`CARGO_MANIFEST_DIR`, for one), in the checkout that built or
  restored them, and gives it as the reason a unit is compiled in another
  checkout; `crateshare.deny-checkout-paths` turns them into an error. The
  fix is to read the path while the program runs (`std::env::var` rather
  than `env!`, or a path found from the executable) instead of when it is
  compiled.
- Paths inside the checkout are written relative to the workspace root in
  diagnostics, panics and debug info (`--remap-path-prefix`).
- On macOS with unpacked debug info, the debug info of a restored program
  points to the objects of the checkout that built it.
- Dynamic libraries (`dylib`, `cdylib`) record their own path on macOS,
  where programs linking them look for them, so they are only restored in
  the checkout that built them. A crate that is also an `rlib` does not
  bind the crates depending on it: they link the `rlib`. Procedural macros record it too but are
  loaded by rustc by path, so they are shared; the copy in another checkout
  names the path of the checkout that built it.
- Debug info in a directory (`.dSYM`) is not stored.
- Files a build script or a procedural macro reads without telling rustc
  are only covered when they belong to the package being compiled, and
  environment variables they read without telling rustc are not covered,
  as with Cargo, which does not rebuild when they change either. Among
  these is `CARGO`, the path of Cargo: units are shared between
  installations of the same version of Cargo (a unit built through
  `RUSTC_WRAPPER` keeps the path, as it is, in its key).
- Build scripts of path packages not listed in `build-scripts` run in
  every checkout.
- A crate that reads its own path (`env!("CARGO_MANIFEST_DIR")`) into what
  it builds is compiled in every checkout, from scratch: a new checkout has
  no incremental cache of it yet.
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
  checkout until `cargo crateshare warm` made it, unless the checkout compiled it
  before or `share-incremental` started one. An edit before then compiles it, and the crates depending on it,
  in full. Crates only checked (`cargo check`, `cargo clippy`) are not
  warmed.
- `cargo crateshare why` names what changed since the last build of a crate in
  this build directory; the first build of a crate here cannot tell, nor a
  build that found its key in the store but no entry whose inputs match
  (then the first input that differs is named).
