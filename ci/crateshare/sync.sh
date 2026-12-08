#!/bin/bash
# Merges a branch of Cargo into crateshare, the way crateshare follows Cargo:
# each stable release branch (`rust-1.N.0`) is merged into `main` once it is
# released, so the history is never rewritten.
#
# usage: sync.sh <upstream-ref>           merge it into the current branch
#        sync.sh <upstream-ref> --check   only list the files that conflict
#
# The remote `upstream` is https://github.com/rust-lang/cargo.git; it is added
# when missing. Exits 1 with the conflicting files listed when the merge does
# not apply cleanly, leaving the working tree as it was.
set -eu
ref=${1:?usage: sync.sh <upstream-ref> [--check]}
mode=${2:-merge}

git remote get-url upstream >/dev/null 2>&1 ||
  git remote add upstream https://github.com/rust-lang/cargo.git
git fetch -q upstream "$ref"
theirs=$(git rev-parse FETCH_HEAD)
# .gitattributes 里标了 merge=ours 的文件（README）留我们自己的
git config merge.ours.driver true

if git merge-base --is-ancestor "$theirs" HEAD; then
  echo "already merged: $ref ($theirs)"
  exit 0
fi

if [ "$mode" = --check ]; then
  if out=$(git merge-tree --write-tree --name-only HEAD "$theirs"); then
    echo "merges cleanly: $ref ($theirs)"
    exit 0
  fi
  echo "conflicts merging $ref ($theirs):"
  # 第一行是合并出的树，之后到空行为止是冲突文件
  echo "$out" | sed -n '2,/^$/p' | sed '/^$/d; s/^/  /'
  exit 1
fi

if ! git merge --no-ff --no-edit -m "chore: 合入上游 Cargo $ref" "$theirs"; then
  echo "conflicts merging $ref ($theirs):"
  git diff --name-only --diff-filter=U | sed 's/^/  /'
  git merge --abort
  exit 1
fi
echo "merged $ref ($theirs)"
