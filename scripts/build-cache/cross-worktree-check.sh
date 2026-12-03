#!/usr/bin/env bash
# Checks that a fresh worktree gets its build from the cache (kache) after another worktree built
# the same code.
#
# Usage: scripts/build-cache/cross-worktree-check.sh [cargo args...]
#   default cargo args: test --workspace --no-run
#
# Makes two scratch worktrees at HEAD, applies this checkout's uncommitted changes (staged and
# unstaged; untracked files are not copied) to both, builds in the first, then in the second, and
# reports what the second one compiled. Everything the second compiles is a unit whose cache key
# depends on the checkout. Each worktree needs a full target dir (about 20G for the test build).
# Both are removed afterwards unless KEEP=1.
#
# Environment: WORKTREE_DIR (default: .worktrees next to the main checkout), KEEP=1.
set -euo pipefail

# Unix time in ms. GNU date has %N; BSD/macOS date does not, so use Python (kache-events.py needs it anyway).
now_ms() { python3 -c 'import time; print(int(time.time() * 1000))'; }

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
src=$(git rev-parse --show-toplevel)
common=$(git rev-parse --path-format=absolute --git-common-dir)
wt_dir=${WORKTREE_DIR:-$(dirname "$common")/.worktrees}
args=("$@")
[ ${#args[@]} -eq 0 ] && args=(test --workspace --no-run)

if [ -n "$(git -C "$src" ls-files --others --exclude-standard)" ]; then
    echo "warning: untracked files are not copied into the scratch worktrees (git add them to include them)" >&2
fi

mkdir -p "$wt_dir"
wt_dir=$(cd "$wt_dir" && pwd)
run_dir=$(mktemp -d "$wt_dir/xwt-check-XXXXXX")
wts=("$run_dir/a" "$run_dir/b")
cleanup() {
    [ "${KEEP:-}" = 1 ] && { echo "kept: ${wts[*]}"; return; }
    for w in "${wts[@]}"; do
        if [ -d "$w" ]; then git -C "$src" worktree remove --force "$w" || echo "could not remove $w" >&2; fi
    done
    rm -f "$run_dir/changes.patch"
    rmdir "$run_dir" 2>/dev/null || true
    git -C "$src" worktree prune || true
}
trap cleanup EXIT

patch="$run_dir/changes.patch"
git -C "$src" diff HEAD --binary > "$patch"
for w in "${wts[@]}"; do
    git -C "$src" worktree add -q --detach "$w" HEAD
    [ -s "$patch" ] && git -C "$w" apply --index "$patch"
done
rm -f "$patch"

for w in "${wts[@]}"; do
    start_ms=$(now_ms)
    echo "== cargo ${args[*]} in $w"
    (cd "$w" && cargo "${args[@]}" -q) || { echo "build failed in $w" >&2; exit 1; }
    echo "   took $(( ($(now_ms) - start_ms) / 1000 ))s"
    last_start=$start_ms
done

echo
echo "== the second worktree"
echo "   Anything it compiled has a cache key that depends on the checkout. Expected: only the"
echo "   build-script runs of eyre, workspace-hack and irys-c (under a second each)."
"$here/kache-events.py" "${wts[1]}" --since-ms "$last_start"
