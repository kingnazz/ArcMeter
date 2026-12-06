#!/usr/bin/env bash
# Collector benchmark: before (base commit, via a git worktree) vs after (this tree).
#
#   scripts/bench/run.sh <work-dir> [base-ref] [scale]
#
# <work-dir> receives the synthetic history, the databases, the base worktree and the
# results; delete it afterwards (the script never touches real provider logs: HOME is
# pointed at <work-dir>/home for the benchmark process only). Linux only: the harness
# reads /proc and the syscall breakdown uses strace.
set -euo pipefail

work=$(realpath -m "${1:?usage: run.sh <work-dir> [base-ref] [scale]}")
base_ref=${2:-3ee1a5b}
scale=${3:-1.0}
repo=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
crate=apps/desktop/src-tauri
results="$work/results"
mkdir -p "$work" "$results"

base_tree="$work/base"
if [ ! -d "$base_tree" ]; then
  git -C "$repo" worktree add --detach "$base_tree" "$base_ref"
fi
cp "$repo/scripts/bench/base_harness.rs" "$base_tree/$crate/src/collectors/bench.rs"
grep -q '^mod bench;' "$base_tree/$crate/src/collectors/mod.rs" ||
  printf '\n#[cfg(test)]\nmod bench;\n' >>"$base_tree/$crate/src/collectors/mod.rs"

build() { # <tree> -> path of the release test binary
  (cd "$1/$crate" && cargo test --release --lib --no-run --message-format=json 2>/dev/null) |
    python3 -c 'import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("profile", {}).get("test") and message.get("executable"):
        print(message["executable"])'
}

regenerate() {
  rm -rf "$work/home"
  python3 "$repo/scripts/bench/generate-history.py" "$work/home" --scale "$scale" >"$results/dataset.json"
  sync
}

run() { # <label> <binary> [wrapper...]
  local label=$1 binary=$2
  shift 2
  regenerate
  HOME="$work/home" ARCMETER_BENCH_HOME="$work/home" ARCMETER_BENCH_DB="$work/$label.db" \
    HOSTNAME=bench "$@" "$binary" --ignored --exact collectors::bench::collection_benchmark \
    --nocapture --test-threads=1 | grep -o 'BENCH.*' >"$results/$label.txt"
}

before_bin=$(build "$base_tree")
after_bin=$(build "$repo")
for rep in 1 2 3; do
  run "before-$rep" "$before_bin"
  run "after-$rep" "$after_bin"
done
for label in before after; do
  binary=$([ "$label" = before ] && echo "$before_bin" || echo "$after_bin")
  run "$label-strace" "$binary" strace -f -qq -o "$results/$label.strace" \
    -e trace=%file,read,pread64,getdents64,write,pwrite64,fsync,fdatasync
  python3 "$repo/scripts/bench/strace-phases.py" "$results/$label.strace" >"$results/$label-syscalls.txt"
  rm -f "$results/$label.strace"
done
cat "$results/dataset.json"
for file in "$results"/*.txt; do
  echo "== $(basename "$file")"
  cat "$file"
done
