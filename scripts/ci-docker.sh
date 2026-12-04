#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
# Copyright 2024-2026 Craton Software Company

# Run an approximation of .github/workflows/ci.yml locally, in Docker, split
# into 4 shards: 3 covering `cargo test --workspace` (the actual test suite,
# ~19,400 #[test] functions across 22 crates) and a 4th covering the other
# CI checks that are cheap enough to run without external secrets, JDK-image
# matrices, or a nightly toolchain.
#
# Usage:
#   scripts/ci-docker.sh                 # build the image, run all 4 shards in parallel
#   scripts/ci-docker.sh --shard 2       # run just one shard (1-4)
#   scripts/ci-docker.sh --sequential    # run shards one at a time instead of in parallel
#   scripts/ci-docker.sh --no-build      # skip the `docker build` step (image already built)
#
# Requires Docker. Each shard runs in its own container against a shared
# cargo-registry cache volume and a per-shard target/ volume (kept separate
# so 4 concurrent `cargo` processes never lock-contend on the same
# incremental-build directory) — neither volume touches the host's own
# target/, so this never collides with a native Windows/macOS build.
#
# WHAT THE 3 TEST SHARDS ARE BALANCED ON. There is no measured per-test
# timing data for this workspace, so "run in +- the same time" is
# approximated by splitting workspace crates into 3 groups with roughly
# equal #[test] COUNTS (computed once via `grep -rc '#\[test\]'`), not
# measured wall-clock time. Count and time correlate but are not the same
# thing — `vm` and `native-builtins` carry the two largest, slowest
# integration-test binaries in the workspace, so shards 1-2 (which each
# anchor on one of those two crates) are the ones most likely to run long
# regardless of count. If a real skew shows up across actual runs, rebalance
# the SHARD*_CRATES arrays below rather than trusting the count split
# blindly.
set -u
set -o pipefail

# Git Bash on Windows rewrites any argument that looks like an absolute
# POSIX path into a Windows path before handing it to docker.exe, which is
# not an MSYS program. That is *wanted* for a genuine host path (the build
# context, the bind-mount source) but wrong for a path meant to be read
# inside the container (`-w /workspace` must NOT become `-w 'C:/Program
# Files/Git/workspace'`, which is the "working directory ... is invalid"
# failure this used to hit). MSYS_NO_PATHCONV=1 turns the rewrite off
# entirely, so host paths need converting by hand instead, via `winpath()`
# below (cygpath ships with Git Bash). Both are no-ops on Linux/macOS,
# where MSYS_NO_PATHCONV is unread and `command -v cygpath` fails.
export MSYS_NO_PATHCONV=1
winpath() {
  if command -v cygpath >/dev/null 2>&1; then cygpath -w "$1"; else printf '%s' "$1"; fi
}

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$HERE/.." && pwd)"
IMAGE="cratonvm-ci-docker"
OUT_DIR="$REPO_ROOT/target/ci-docker"
CARGO_CACHE_VOLUME="cratonvm-ci-cargo-registry"
TARGET_VOLUME="cratonvm-ci-target"

# --- test-suite shards, by workspace package name -------------------------
# ~6643 #[test] functions
SHARD1_CRATES=(cratonvm-vm cratonvm-jit-cuda cratonvm-cli cratonvm-difftest
  cratonvm-native-collections cratonvm-jit-api libcratonvm
  cratonvm-native-builtins-crypto cratonvm-cuda-bridge
  cratonvm-native-builtins-security cratonvm-embed cratonvm-gpu
  cratonvm-jit-aarch64 cratonvm-jit-hip cratonvm-jit-opencl cratonvm-jit-vulkan)
# ~6585 #[test] functions
SHARD2_CRATES=(cratonvm-native-builtins cratonvm-native-builtins-jfr
  cratonvm-native-builtins-jmx cratonvm-classloading cratonvm-native-awt cratonvm-jfr)
# ~6172 #[test] functions
SHARD3_CRATES=(cratonvm-jit cratonvm-gc cratonvm-gc-core cratonvm-gc-gen
  cratonvm-gc-g1 cratonvm-gc-zgc cratonvm-types cratonvm-native-io
  cratonvm-native-api cratonvm-reader cratonvm-aot cratonvm-substrate)

usage() {
  cat >&2 <<'EOF'
usage: scripts/ci-docker.sh [--shard N] [--sequential] [--no-build] [-h|--help]

  --shard N       Run only shard N (1, 2, 3, or 4). Default: run all 4.
  --sequential    Run shards one after another instead of in parallel.
  --no-build      Skip `docker build` (assumes the image already exists).
  -h, --help      Show this help.

Shard 1-3: `cargo test` over a fixed subset of workspace crates (see the
           SHARD*_CRATES arrays at the top of this script).
Shard 4:   fmt, clippy, build, doc, and the fast standalone CI gates that
           need no JDK-image matrix, external secret, or nightly toolchain.
           Does NOT attempt to reproduce jdk-only, fuzz-smoke, miri, or
           publish-libcratonvm — those need a real JDK image matrix / a
           nightly + Miri toolchain / release packaging respectively, which
           this local runner does not set up. See ci.yml directly for those.

Logs land in target/ci-docker/shard-N.log; a summary prints at the end.
EOF
}

SHARD_FILTER=""
PARALLEL=1
DO_BUILD=1
while [ $# -gt 0 ]; do
  case "$1" in
    --shard)
      case "${2:-}" in
        [1-4]) SHARD_FILTER="$2"; shift 2 ;;
        *) echo "--shard requires 1, 2, 3, or 4" >&2; exit 1 ;;
      esac ;;
    --sequential) PARALLEL=0; shift ;;
    --no-build) DO_BUILD=0; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; usage; exit 1 ;;
  esac
done

mkdir -p "$OUT_DIR"

if [ "$DO_BUILD" -eq 1 ]; then
  echo "[ci-docker] building image ($IMAGE) ..." >&2
  docker build -t "$IMAGE" -f "$(winpath "$HERE/docker/Dockerfile")" "$(winpath "$HERE/docker")" || exit 1
fi

docker volume create "$CARGO_CACHE_VOLUME" >/dev/null
docker volume create "$TARGET_VOLUME" >/dev/null

# One target/ volume shared by all 4 shards, not one each. cargo's own
# per-crate file locking already serializes two shards that need to build
# the exact same dependency at the exact same moment -- it does not
# corrupt the target dir, it just makes the second one wait -- and a shared
# volume means shard 2 does not recompile a dependency shard 1 already
# built. It also keeps `/workspace/target` as one consistent mount instead
# of a per-shard volume shadowing the bind-mounted /workspace underneath
# it, which used to make anything a step wrote under target/ (e.g. a
# results file) invisible outside that one container.
run_in_container() {
  # No CARGO_TERM_COLOR override: leave cargo to auto-detect. Forcing
  # `always` here broke gc-flake-gate.sh's own plain-text `sed` parse of
  # cargo's "Executable unittests ... (path)" line -- cargo wraps
  # individual WORDS in color codes, not whole lines, so "Executable" and
  # "unittests" stop being adjacent in the raw bytes (`Executable<ESC[0m>
  # unittests`), and any script doing substring/regex matching on that line
  # silently gets nothing. `docker run` here has no `-t`, so the container's
  # own stdout is already a pipe, not a tty; cargo's default auto-detection
  # already produces plain output without any override.
  # Boot images re-exec with ADDR_NO_RANDOMIZE; Docker's default filter denies personality.
  # Bound rustc parallelism so heavy test targets (like cratonvm-vm) do not OOM
  # Docker Desktop's WSL2 VM.
  local jobs="${CARGO_BUILD_JOBS:-8}"
  local git_mount=()
  local git_common_dir
  if git_common_dir="$(git -C "$REPO_ROOT" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" \
     && [ -n "$git_common_dir" ] && [ "$git_common_dir" != "$REPO_ROOT/.git" ]; then
    git_mount+=(-v "$(winpath "$git_common_dir")":"$git_common_dir":ro)
  fi
  local gpu4j_mount=()
  local gpu4j_host=""
  if [ -d "$REPO_ROOT/../gpu4j" ]; then
    gpu4j_host="$REPO_ROOT/../gpu4j"
  elif [ -n "$git_common_dir" ] && [ -d "$(dirname "$git_common_dir")/../gpu4j" ]; then
    gpu4j_host="$(dirname "$git_common_dir")/../gpu4j"
  fi
  if [ -n "$gpu4j_host" ]; then
    gpu4j_mount+=(-v "$(winpath "$gpu4j_host")":/gpu4j:ro)
    if [ -d "$gpu4j_host/gpu4j-core/src/main/java" ]; then
      gpu4j_mount+=(-e "CRATON_GPU_JAVA_SRC=/gpu4j/gpu4j-core/src/main/java")
    fi
  fi
  docker run --rm --security-opt seccomp=unconfined \
    -e "CARGO_BUILD_JOBS=$jobs" \
    -e "CARGO_INCREMENTAL=${CARGO_INCREMENTAL:-0}" \
    -e "CARGO_PROFILE_DEV_DEBUG=${CARGO_PROFILE_DEV_DEBUG:-0}" \
    "${git_mount[@]}" \
    "${gpu4j_mount[@]}" \
    -v "$(winpath "$REPO_ROOT")":/workspace \
    -v "$CARGO_CACHE_VOLUME":/usr/local/cargo/registry \
    -v "$TARGET_VOLUME":/workspace/target \
    -w /workspace \
    "$IMAGE" bash -lc "$*"
}

# cratonvm-vm has ~270 integration test targets (~15 GB if all linked at once).
# Run the remaining Shard 1 crates and cratonvm-vm's lib/bins/doc first, then
# run vm/tests/*.rs in batches of 12 and unlink each batch's finished test
# binaries from target/debug/{deps,build/cratonvm-vm} so peak disk stays <6 GB.
shard1() {
  local other_args=() c
  for c in "${SHARD1_CRATES[@]}"; do
    [ "$c" = "cratonvm-vm" ] || other_args+=("-p" "$c")
  done
  run_in_container "
    rc=0
    clean_vm_bins() {
      local pat=\"\$1\"
      find target/debug/deps target/debug/build/cratonvm-vm -type f -executable \\
        ! -name '*.*' ! -name 'build*' -name \"\$pat\" -delete 2>/dev/null || true
    }
    cargo test --no-fail-fast ${other_args[*]} || rc=1
    cargo test --no-fail-fast -p cratonvm-vm --lib --bins || rc=1
    clean_vm_bins 'cratonvm_vm-*'
    clean_vm_bins 'bench_*'
    batch_flags=()
    batch_stems=()
    for f in vm/tests/*.rs; do
      stem=\"\$(basename \"\$f\" .rs)\"
      batch_flags+=(--test \"\$stem\")
      batch_stems+=(\"\$stem\")
      if [ \"\${#batch_stems[@]}\" -ge 12 ]; then
        cargo test --no-fail-fast -p cratonvm-vm \"\${batch_flags[@]}\" || rc=1
        for s in \"\${batch_stems[@]}\"; do clean_vm_bins \"\${s}-*\"; done
        batch_flags=()
        batch_stems=()
      fi
    done
    if [ \"\${#batch_stems[@]}\" -gt 0 ]; then
      cargo test --no-fail-fast -p cratonvm-vm \"\${batch_flags[@]}\" || rc=1
      for s in \"\${batch_stems[@]}\"; do clean_vm_bins \"\${s}-*\"; done
    fi
    cargo test --no-fail-fast -p cratonvm-vm --doc || rc=1
    exit \"\$rc\"
  "
}

shard2() {
  run_in_container \
    "cargo test --no-fail-fast $(printf -- '-p %s ' "${SHARD2_CRATES[@]}")"
}

shard3() {
  run_in_container \
    "cargo test --no-fail-fast $(printf -- '-p %s ' "${SHARD3_CRATES[@]}")"
}

# Everything from ci.yml that is: (a) not part of `cargo test --workspace`
# itself, and (b) runnable with nothing beyond a stable toolchain + JDK 25 in
# this container. Mirrors, in order: the `fmt` job's whole-tree form (the
# real `fmt` job in CI only checks files changed vs. a PR base — there is no
# such base locally, so this runs the same `cargo fmt --all -- --check`
# build-and-test's own fmt step uses), the deprecated-feature-alias cfg
# grep, the workspace build, clippy, the doc build, and three of the
# repo's own gate scripts that don't need a JDK-image matrix.
#
# Each step runs even if an earlier one failed (no `&&` chain), and prints a
# "CI-DOCKER-STEP:<name>:PASS|FAIL" marker to its own stdout on the way —
# which lands in target/ci-docker/shard-4.log via run_shard()'s redirect,
# the same as everything else this container prints. diagnose_shard() below
# greps the log for that marker; that is what lets the top-level summary
# name exactly which of these 8 checks are red instead of just reporting
# shard 4's overall exit code. A step whose own prerequisite is missing
# (e.g. clippy after a build that failed to produce what it needs) still
# reports FAIL for itself rather than being skipped, so a red build doesn't
# quietly hide whether the later steps would also fail.
shard4() {
  run_in_container '
    step() {
      local name="$1"; shift
      echo "== $name =="
      if "$@"; then
        echo "CI-DOCKER-STEP:$name:PASS"
      else
        echo "CI-DOCKER-STEP:$name:FAIL"
      fi
    }
    fmt_check() {
      git config --global --add safe.directory /workspace 2>/dev/null || true
      local base="HEAD"
      if git rev-parse --verify origin/dev >/dev/null 2>&1; then
        base="$(git merge-base origin/dev HEAD)"
      fi
      python3 tools/check_changed_rust_formatting.py "$base" HEAD
    }
    cfg_alias_check() {
      ! git grep -n -I -E "cfg\([^)]*\"(experimental-jmx|experimental-tls)\"" -- "*.rs"
    }
    step "fmt (changed lines)"          fmt_check
    step "deprecated feature-alias cfg" cfg_alias_check
    step "cargo build --workspace"      cargo build --workspace
    step "cargo clippy -D warnings"     cargo clippy --all-targets -- -D warnings
    step "cargo doc --workspace"        cargo doc --workspace --no-deps
    step "check-no-diag-prints.sh"      bash scripts/check-no-diag-prints.sh
    step "merge-parse-check.sh"         bash scripts/merge-parse-check.sh
    step "gc-flake-gate.sh"             bash scripts/gc-flake-gate.sh
  ' || return $?
  ! grep -q "CI-DOCKER-STEP:.*:FAIL$" "$OUT_DIR/shard-4.log"
}

# For a FAILing shard, pull a short, specific excerpt out of its log instead
# of leaving the reader to go open target/ci-docker/shard-N.log themselves.
diagnose_shard() {
  local n="$1" log="$OUT_DIR/shard-$n.log"
  if [ "$n" = "4" ]; then
    if grep -q "^CI-DOCKER-STEP:" "$log" 2>/dev/null; then
      grep "^CI-DOCKER-STEP:.*:FAIL$" "$log" | sed -E 's/^CI-DOCKER-STEP:(.*):FAIL$/    FAILED STEP: \1/'
    else
      echo "    (no step markers in the log -- the container likely never started; see the log)"
    fi
    return
  fi
  # Shards 1-3: a cargo compile error, or named test failures, whichever the
  # log actually contains -- printed in the order cargo would report them.
  local compile_errors test_failures
  compile_errors="$(grep -E '^error(\[E[0-9]+\])?:' "$log" 2>/dev/null | sort -u | head -10)"
  test_failures="$(grep -E '^(test .* FAILED|failures:)$' "$log" 2>/dev/null | grep -v '^failures:$' | sort -u | head -20)"
  if [ -n "$compile_errors" ]; then
    echo "    COMPILE ERRORS:"
    echo "$compile_errors" | sed 's/^/      /'
  elif [ -n "$test_failures" ]; then
    echo "    FAILED TESTS:"
    echo "$test_failures" | sed 's/^/      /'
  else
    echo "    (no recognized error/test-failure pattern -- last 5 log lines:)"
    tail -5 "$log" | sed 's/^/      /'
  fi
}

run_shard() {
  local n="$1" log="$OUT_DIR/shard-$1.log"
  echo "[ci-docker] shard $n starting, log: $log" >&2
  case "$n" in
    1) shard1 ;;
    2) shard2 ;;
    3) shard3 ;;
    4) shard4 ;;
  esac > "$log" 2>&1
  echo "$?" > "$OUT_DIR/shard-$n.rc"
}

SHARDS_TO_RUN=(1 2 3 4)
if [ -n "$SHARD_FILTER" ]; then
  SHARDS_TO_RUN=("$SHARD_FILTER")
fi

rm -f "$OUT_DIR"/shard-*.rc

if [ "$PARALLEL" -eq 1 ] && [ "${#SHARDS_TO_RUN[@]}" -gt 1 ]; then
  # Pre-populate the shared registry cache before concurrent cargo invocations
  # so two shards never race unpacking the same crate, and bound per-shard
  # rustc parallelism so 4 concurrent builds do not OOM.
  run_in_container "cargo fetch --locked" >/dev/null || exit 1
  : "${CARGO_BUILD_JOBS:=8}"
  export CARGO_BUILD_JOBS
  pids=()
  for n in "${SHARDS_TO_RUN[@]}"; do
    run_shard "$n" &
    pids+=("$!")
  done
  for pid in "${pids[@]}"; do
    wait "$pid"
  done
else
  for n in "${SHARDS_TO_RUN[@]}"; do
    run_shard "$n"
  done
fi

echo
echo "===== ci-docker summary ====="
FAILED=0
for n in "${SHARDS_TO_RUN[@]}"; do
  rc="$(cat "$OUT_DIR/shard-$n.rc" 2>/dev/null || echo "?")"
  if [ "$rc" = "0" ]; then
    echo "shard $n: PASS"
  else
    echo "shard $n: FAIL (exit $rc) -- full log: $OUT_DIR/shard-$n.log"
    diagnose_shard "$n"
    FAILED=1
  fi
done

exit "$FAILED"
