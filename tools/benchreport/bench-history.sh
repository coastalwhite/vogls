#!/usr/bin/env bash
# Benchmark every commit from START up to and including END (default: HEAD) and add the
# results to the benchmark history.
#
#     tools/benchreport/bench-history.sh START [END]
#
# 1. Builds the `vogls` CLI with the `dist` profile for each commit in START..END (START
#    itself included) in a scratch git worktree, so the working tree is never touched.
#    The worktree is set up once with `just integration-test-setup` and then switched from
#    commit to commit. Binaries land in `bench/bin/<hash>`; existing ones are reused.
# 2. Builds `vogls-test` (debug profile) from the current working tree.
# 3. Runs `vogls-test bench --cli bench/bin/<hash> --output bench/<hash>.ndjson --runs 5` for
#    each commit; an existing `bench/<hash>.ndjson` is reused.
# 4. Adds every result to the history with `history.py add bench/<hash>.ndjson --commit <hash>`,
#    skipping commits that are already in the database.
#
# Environment: RUNS (default 5) overrides the number of runs per benchmark.

set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
    echo "usage: $0 START [END]" >&2
    exit 1
fi

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
cd "$ROOT"

START=$(git rev-parse --verify "$1^{commit}")
END=$(git rev-parse --verify "${2:-HEAD}^{commit}")
RUNS=${RUNS:-5}

BENCH_DIR="$ROOT/bench"
BIN_DIR="$BENCH_DIR/bin"
WORKTREE="$ROOT/target/bench-history/worktree"
# Shared across commits, so consecutive builds stay incremental.
BUILD_TARGET="$ROOT/target/bench-history/target"
HISTORY="$ROOT/tools/benchreport/history.py"
DATABASE="$ROOT/tools/benchreport/database.ndjson"

mapfile -t COMMITS < <(echo "$START"; git rev-list --reverse "$START..$END")
echo "==> ${#COMMITS[@]} commits from ${START:0:12} to ${END:0:12}"

mkdir -p "$BIN_DIR"

# --------------------------------------------------------------------------------------------
# 1. Build the CLI for every commit
# --------------------------------------------------------------------------------------------

cleanup() {
    if [[ -d "$WORKTREE" ]]; then
        git worktree remove --force "$WORKTREE" >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT

BUILT=()
for commit in "${COMMITS[@]}"; do
    bin="$BIN_DIR/$commit"
    if [[ -x "$bin" ]]; then
        echo "==> [${commit:0:12}] CLI already built"
        BUILT+=("$commit")
        continue
    fi

    echo "==> [${commit:0:12}] building CLI: $(git show -s --format=%s "$commit")"
    if [[ ! -d "$WORKTREE" ]]; then
        # Set up the worktree (submodules, prebuilt test assets) once; later commits only
        # switch the checkout.
        git worktree add --detach --force "$WORKTREE" "$commit" >/dev/null
        (cd "$WORKTREE" && just integration-test-setup)
    else
        git -C "$WORKTREE" checkout --quiet --detach --force "$commit"
    fi

    if (cd "$WORKTREE" && CARGO_TARGET_DIR="$BUILD_TARGET" \
            cargo build --profile dist --bin vogls); then
        cp "$BUILD_TARGET/dist/vogls" "$bin"
        BUILT+=("$commit")
    else
        echo "!!> [${commit:0:12}] build failed, skipping" >&2
    fi
done

cleanup

# --------------------------------------------------------------------------------------------
# 2. Build vogls-test from the working tree
# --------------------------------------------------------------------------------------------

echo "==> building vogls-test (debug)"
cargo build --bin vogls-test
VOGLS_TEST="$ROOT/target/debug/vogls-test"

# --------------------------------------------------------------------------------------------
# 3. Benchmark every commit
# --------------------------------------------------------------------------------------------

BENCHED=()
for commit in "${BUILT[@]}"; do
    out="$BENCH_DIR/$commit.ndjson"
    if [[ -s "$out" ]]; then
        echo "==> [${commit:0:12}] benchmark results already present"
        BENCHED+=("$commit")
        continue
    fi

    echo "==> [${commit:0:12}] benchmarking"
    if "$VOGLS_TEST" bench --cli "$BIN_DIR/$commit" --output "$out.partial" --runs "$RUNS"; then
        mv "$out.partial" "$out"
        BENCHED+=("$commit")
    else
        rm -f "$out.partial"
        echo "!!> [${commit:0:12}] benchmark failed, skipping" >&2
    fi
done

# --------------------------------------------------------------------------------------------
# 4. Add the results to the history
# --------------------------------------------------------------------------------------------

for commit in "${BENCHED[@]}"; do
    if [[ -f "$DATABASE" ]] && grep -q "\"commit\":\"$commit\"" "$DATABASE"; then
        echo "==> [${commit:0:12}] already in history"
        continue
    fi
    uv run "$HISTORY" add "$BENCH_DIR/$commit.ndjson" --commit "$commit"
done

echo "==> done: ${#BENCHED[@]}/${#COMMITS[@]} commits benchmarked"
