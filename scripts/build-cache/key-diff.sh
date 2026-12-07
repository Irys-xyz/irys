#!/usr/bin/env bash
# Shows which inputs of one crate's cache key differ between two checkouts.
#
# Usage: scripts/build-cache/key-diff.sh <checkout-a> <checkout-b> <crate_name> [cargo args...]
#   crate_name: the rustc crate name as kache logs it (underscores, e.g. irys_utils or
#               irys_chain_tests for a test binary)
#   default cargo args: build --workspace
#
# Runs the cargo command in each checkout with KACHE_LOG=trace and diffs the `[key:<crate_name>]`
# lines, leaving out kache's bookkeeping lines (how it got the inputs, not what they are). kache
# already writes the checkout path as <WORKSPACE>; any other copy becomes <checkout>. Use it on a unit that
# cross-worktree-check.sh shows compiling in the second worktree. The usual answers: an env var
# (`env:` lines), a source or include path, or a linked native library (`native_archive:` lines,
# whose hash changes when the library embeds its build directory).
#
# kache only computes a key when cargo runs rustc, so make cargo rerun the unit first, e.g. touch
# its source file in both checkouts (mtime only: the key hashes contents, not times).
set -euo pipefail
[ $# -ge 3 ] || { sed -n '2,17p' "$0"; exit 2; }
a=$(cd "$1" && pwd); b=$(cd "$2" && pwd); crate=$3; shift 3
args=("$@"); [ ${#args[@]} -eq 0 ] && args=(build --workspace)

tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
for side in a b; do
    dir=${!side}
    if ! (cd "$dir" && KACHE_LOG=trace cargo "${args[@]}") > "$tmp/$side.log" 2>&1; then
        grep -vF 'kache::' "$tmp/$side.log" | tail -20 >&2
        echo "cargo ${args[*]} failed in $dir (full log: $tmp/$side.log)" >&2
        trap - EXIT
        exit 1
    fi
    { grep -F "[key:$crate]" "$tmp/$side.log" || true; } \
        | sed -E 's/^[^[]*//' \
        | { grep -vE "^\[key:$crate\] (inputs=|out_dir_alias|native_bundle_audit$)" || true; } \
        | CHECKOUT=$dir awk '{ d = ENVIRON["CHECKOUT"]; while ((i = index($0, d)) > 0) $0 = substr($0, 1, i - 1) "<checkout>" substr($0, i + length(d)); print }' \
        | sort -u > "$tmp/$side"
    echo "$side: $(wc -l < "$tmp/$side") key lines for $crate"
done
for side in a b; do
    [ -s "$tmp/$side" ] || { echo "no [key:$crate] lines in $side: did cargo rerun $crate? (touch its source)" >&2; exit 1; }
done
if diff "$tmp/a" "$tmp/b" > "$tmp/diff"; then
    echo "key inputs identical"
else
    cat "$tmp/diff"
fi
