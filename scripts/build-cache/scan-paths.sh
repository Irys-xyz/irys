#!/usr/bin/env bash
# Lists build outputs that contain the checkout's absolute path.
#
# Usage: scripts/build-cache/scan-paths.sh [checkout] [profile-dir]
#   defaults: the current checkout, target/debug
#
# Scans the executables in <profile-dir>/deps and the static libraries (*.a) that build scripts
# left in <profile-dir>/build. A static library that contains the path differs byte for byte in
# every worktree, and kache hashes the native libraries an executable links into that
# executable's key, so every executable linking it gets a new key per worktree. Paths outside
# target/ in an executable usually mean env!("CARGO_MANIFEST_DIR"), file!() or include_*! of an
# absolute path; kache keeps such outputs local to the checkout.
#
# Old build dirs that cargo no longer uses show up too (cargo never deletes them); check that a
# listed library belongs to a crate still in the build, or scan a fresh worktree.
set -euo pipefail
root=$(cd "${1:-$(git rev-parse --show-toplevel)}" && pwd)
prof=${2:-$root/target/debug}

command -v strings >/dev/null || { echo "scan-paths.sh needs strings (binutils)" >&2; exit 1; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
failed=0

# Prints "<count> <file>" for each file in $tmp/files whose strings contain the checkout path.
# mode all: every copy of the path; mode outside-target: copies not under target/.
scan() {
    local mode=$1 f n
    : > "$tmp/found"
    while IFS= read -r f; do
        if ! strings -n 8 "$f" > "$tmp/strings"; then
            echo "  could not read $f" >&2; failed=1; continue
        fi
        # grep exits 1 for no match; anything above that is an error.
        if [ "$mode" = all ]; then
            n=$(grep -cF "$root" "$tmp/strings") || [ $? -eq 1 ] || { failed=1; continue; }
        else
            # One output line per occurrence: "<root>/target/", or "<root>" for any other copy
            # (grep takes the longest match). Count the second kind.
            n=$(grep -oF -e "$root/target/" -e "$root" "$tmp/strings" | grep -cvxF "$root/target/") \
                || [ $? -eq 1 ] || { failed=1; continue; }
        fi
        if [ "$n" -gt 0 ]; then echo "  $n  ${f#"$prof"/}" >> "$tmp/found"; fi
    done < "$tmp/files"
}

echo "== static libraries from build scripts (any copy of the path makes the archive per-checkout)"
if [ -d "$prof/build" ]; then
    find "$prof/build" -name '*.a' -type f > "$tmp/files"
    scan all
    sort -rn "$tmp/found"
else
    echo "  (no $prof/build)"
fi

echo "== executables with the path outside target/"
if [ -d "$prof/deps" ]; then
    find "$prof/deps" -maxdepth 1 -type f -perm -u+x ! -name '*.so' ! -name '*.d' | sort > "$tmp/files"
    scan outside-target
    cat "$tmp/found"
else
    echo "  (no $prof/deps)"
fi

if [ "$failed" != 0 ]; then
    echo "some files could not be scanned (see above)" >&2
    exit 1
fi
echo "done"
