#!/bin/bash
# Compares Cargo and crateshare on git worktrees of one project:
#
#   A. N fresh worktrees of the same commit, built one after another:
#      time of each build, and the disk used by all of them.
#   B. In the second worktree: edit a crate, edit it again, undo the edit;
#      the median of RUNS runs.
#   C. A new worktree, built, then edited right away: the first edit in a
#      checkout that took its crates from the others.
#   D. A build with nothing to do.
#   E. The disk used by all worktrees, once background work ended.
#   F. Two worktrees editing the same crate and building at once, as two
#      agents would: the time of each build.
#
# Disk is measured as the free space the volume lost (clones of the same
# blocks count once), after the background work of each tool ended.
#
# usage: worktrees.sh <work-dir>
# environment:
#   TC        rust toolchain all of them use (default 1.100.0)
#   PROJECT   git URL (default https://github.com/longbridge/nsh)
#   REV       commit (default: the default branch's head)
#   PKG       package built (default nsh-cli)
#   EDIT      file edited, relative to the worktree (default crates/nsh-core/src/lib.rs)
#   WORKTREES default 5; RUNS default 3
#   OURS      directory holding crateshare's `cargo` and `crateshare`
#   TOOLS     which to run, default "stock ours": Cargo, and crateshare with
#             its defaults; "stable" is crateshare with `fast-dev = false`;
#             "lean" is crateshare with lean debug info (line tables for
#             workspace members, none for dependencies); "share" is
#             crateshare with `share-incremental` on, and "share-lean" both
set -u
W=$1
TC=${TC:-1.100.0}
PROJECT=${PROJECT:-https://github.com/longbridge/nsh}
PKG=${PKG:-nsh-cli}
EDIT=${EDIT:-crates/nsh-core/src/lib.rs}
WORKTREES=${WORKTREES:-5}
RUNS=${RUNS:-3}
TOOLS=${TOOLS:-stock ours}
mkdir -p "$W" || exit 2
W=$(cd "$W" && pwd)
OUT=${KBOARD_OUT:-$W}

RUSTC=$(rustup which --toolchain "$TC" rustc) || exit 2
RUSTDOC=$(rustup which --toolchain "$TC" rustdoc) || exit 2
STOCK=$(rustup which --toolchain "$TC" cargo) || exit 2
# 各组用同一个 rustc；工具链文件里列的交叉编译目标不装
export RUSTUP_TOOLCHAIN=$TC RUSTC RUSTDOC
export CARGO_HOME=$W/home
mkdir -p "$CARGO_HOME/bin"
[ -n "${OURS:-}" ] && cp "$OURS/cargo-crateshare" "$CARGO_HOME/bin/cargo-crateshare"

if [ ! -d "$W/repo" ]; then
  git clone -q "$PROJECT" "$W/repo" || exit 2
fi
REV=${REV:-$(git -C "$W/repo" rev-parse HEAD)}
git -C "$W/repo" checkout -q --detach "$REV" || exit 2
(cd "$W/repo" && "$STOCK" fetch -q) || exit 2

now() { python3 -c 'import time;print(time.time())'; }
since() { python3 -c "import time;print(round(time.time()-$1,1))"; }
free_kb() { df -k "$W" | awk 'NR==2{print $4}'; }
gb() { python3 -c "print(round(($1)/1048576,2))"; }
median() { python3 -c "import statistics,sys;print(statistics.median(float(x) for x in sys.argv[1:]))" "$@"; }
say() { echo "$*" | tee -a "$OUT/bench.txt"; }

# 这次基准起的后台预热、清理结束再量盘（它们的参数里有工作目录）
quiet() {
  local n=0
  while pgrep -f "crateshare (warm|gc) .*$W" >/dev/null && [ $n -lt 900 ]; do
    sleep 2; n=$((n + 2))
  done
  sleep 2
}

build() {
  local tool=$1 dir=$2
  case $tool in
    stock) (cd "$dir" && "$STOCK" build -q -p "$PKG") ;;
    ours | stable | lean | share | share-lean | fast)
      # 启动器在构建前做的事：叫后台预热让路
      [ -f "$dir/target/crateshare/warm.lock" ] && : >"$dir/target/crateshare/warm.stop"
      if [ "$tool" = lean ] || [ "$tool" = share-lean ]; then
        (cd "$dir" && "$OURS/cargo" build -q -p "$PKG" \
          --config 'profile.dev.debug="line-tables-only"' \
          --config 'profile.dev.package."*".debug=false')
      else
        (cd "$dir" && "$OURS/cargo" build -q -p "$PKG")
      fi
      ;;
  esac
}

timed() {
  local s; s=$(now)
  build "$@" >>"$OUT/build-$1.log" 2>&1 || { say "FAILED $*"; tail -20 "$OUT/build-$1.log"; exit 1; }
  since "$s"
}

worktree() {
  git -C "$W/repo" worktree add -q --detach "$1" "$REV" || exit 2
}

say "machine $(sysctl -n hw.ncpu 2>/dev/null || nproc) cores, toolchain $($RUSTC -V)"
say "project $PROJECT $REV, package $PKG"
for tool in $TOOLS; do
  T=$W/$tool-$(date +%s)
  mkdir -p "$T"
  if [ "$tool" = ours ] || [ "$tool" = stable ] || [ "$tool" = lean ] || [ "$tool" = share ] || [ "$tool" = share-lean ] || [ "$tool" = fast ]; then
    mkdir -p "$T/.cargo"
    printf '[crateshare]\nstore = "store"\n' >"$T/.cargo/config.toml"
    case $tool in
      share*) printf 'share-incremental = true\n' >>"$T/.cargo/config.toml" ;;
      fast) printf 'fast-dev = true\n' >>"$T/.cargo/config.toml" ;;
      stable) printf 'fast-dev = false\n' >>"$T/.cargo/config.toml" ;;
    esac
  fi
  quiet
  f0=$(free_kb)
  total=0
  for i in $(seq 1 "$WORKTREES"); do
    worktree "$T/wt-$i"
    t=$(timed "$tool" "$T/wt-$i")
    total=$(python3 -c "print(round($total+$t,1))")
    say "A $tool worktree $i build ${t}s disk $(gb "$f0 - $(free_kb)")GB"
  done
  quiet
  say "A $tool total ${total}s disk $(gb "$f0 - $(free_kb)")GB"

  for i in 3 4; do
    printf '\npub fn crateshare_bench_f%s() -> u32 { %s }\n' "$i" "$i" >>"$T/wt-$i/$EDIT"
  done
  s=$(now)
  for i in 3 4; do
    (timed "$tool" "$T/wt-$i" >"$T/f-$i") &
  done
  wait
  say "F $tool two worktrees editing the same crate at once $(cat "$T/f-3")s and $(cat "$T/f-4")s, both done in $(since "$s")s"
  quiet

  wt=$T/wt-2
  cp "$wt/$EDIT" "$T/edit.orig"
  e1=(); e2=(); un=()
  for r in $(seq 1 "$RUNS"); do
    printf '\npub fn crateshare_bench_a%s() -> u32 { %s }\n' "$r" "$r" >>"$wt/$EDIT"
    e1+=("$(timed "$tool" "$wt")")
    printf '\npub fn crateshare_bench_b%s() -> u32 { %s }\n' "$r" "$r" >>"$wt/$EDIT"
    e2+=("$(timed "$tool" "$wt")")
    cp "$T/edit.orig" "$wt/$EDIT"
    un+=("$(timed "$tool" "$wt")")
  done
  say "B $tool edit $(median "${e1[@]}")s again $(median "${e2[@]}")s undo $(median "${un[@]}")s (runs: ${e1[*]} / ${e2[*]} / ${un[*]})"
  say "D $tool nothing-to-do $(timed "$tool" "$wt")s"

  n=$((WORKTREES + 1))
  worktree "$T/wt-$n"
  t=$(timed "$tool" "$T/wt-$n")
  printf '\npub fn crateshare_bench_c() -> u32 { 0 }\n' >>"$T/wt-$n/$EDIT"
  c=$(timed "$tool" "$T/wt-$n")
  say "C $tool new worktree build ${t}s, edit right away ${c}s"
  quiet
  sleep 30
  printf '\npub fn crateshare_bench_d() -> u32 { 1 }\n' >>"$T/wt-$n/$EDIT"
  say "C $tool same worktree, edit after background work ended $(timed "$tool" "$T/wt-$n")s"
  quiet
  say "E $tool disk, all worktrees $(gb "$f0 - $(free_kb)")GB"
done
say "work dir $W"
