#!/usr/bin/env python3
"""Summarise kache's compile events for one checkout: what came from the cache and what compiled.

Usage: kache-events.py <checkout-root> [--since-ms UNIX_MS] [--window 3h] [--top N]

Reads `kache stats --since <window> --root <checkout-root> --format json`. With --since-ms, only
events that started at or after that time count, so one build can be told apart from earlier ones.

Results:
  local_hit  restored from the cache.
  miss       compiled; the output was new to the cache.
  dup        compiled, and the output turned out to be byte-identical to something already stored
             under a different key. A dup across worktrees means a key input differs while the
             output does not: an absolute path, an environment value, or the hash of a native
             library linked into an executable. See docs/99-reference/08-build-cache.md.
"""

import argparse
import collections
import json
import subprocess
import sys


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("root", help="checkout root, as kache records it (the workspace directory)")
    ap.add_argument("--since-ms", type=int, default=0, help="only events starting at or after this unix time in ms")
    ap.add_argument("--window", default="3h", help="kache stats --since window (default 3h)")
    ap.add_argument("--top", type=int, default=15, help="compiled units to list (default 15)")
    args = ap.parse_args()

    out = subprocess.run(
        ["kache", "stats", "--since", args.window, "--root", args.root, "--format", "json"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    events = [
        e
        for e in json.loads(out).get("all_events", [])
        if e.get("root") == args.root and e.get("start_unix_ms", 0) >= args.since_ms
    ]
    if not events:
        print(f"no kache events for {args.root} in the window", file=sys.stderr)
        return 1

    results = collections.Counter(e["result"] for e in events)
    print(f"{args.root}: {len(events)} units: " + ", ".join(f"{k} {v}" for k, v in results.most_common()))
    hit_s = sum(e.get("compile_time_ms", 0) for e in events if e["result"] == "local_hit") / 1000
    print(f"  compile time served from cache: {hit_s:.0f}s")

    compiled = sorted(
        (e for e in events if e["result"] != "local_hit"),
        key=lambda e: -e.get("compile_time_ms", 0),
    )
    if compiled:
        print(f"  compiled, by compile time (top {args.top}):")
        for e in compiled[: args.top]:
            name = e["crate_name"]
            if name == "build_script_run" and e.get("package"):
                name = f"build_script_run ({e['package']})"
            print(f"    {e['result']:5} {e.get('compile_time_ms', 0) / 1000:7.1f}s  {name}  key {e.get('cache_key', '')[:16]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
