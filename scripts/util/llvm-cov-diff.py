#!/usr/bin/env python3
"""Capture and diff production line coverage via `cargo llvm-cov --json`.

Designed for refactoring and test-trimming workflows where cuts must not reduce
production code coverage. Compares per-line execution counts while ignoring
test files, build scripts, and brace-balanced `#[cfg(test)]` blocks (resolved
against `--base-ref` for the baseline and `--after-ref` or the working tree
for the after report, so shifted test line numbers never cause false positives).

Examples:
  # Capture baseline on master
  scripts/util/llvm-cov-diff.py capture irys-database /tmp/db.base.json

  # Capture after edits (use --no-nextest for crates with >60s proptests)
  scripts/util/llvm-cov-diff.py capture irys-data-tree /tmp/dt.after.json --no-nextest

  # Diff production line coverage (exits 1 if any production line regressed)
  scripts/util/llvm-cov-diff.py diff /tmp/db.base.json /tmp/db.after.json --show-lines
"""
from __future__ import annotations

import argparse
import json
import os
import re
import signal
import subprocess
import sys

signal.signal(signal.SIGPIPE, signal.SIG_DFL)


def find_repo_root() -> str:
    return subprocess.check_output(
        ["git", "rev-parse", "--show-toplevel"], text=True
    ).strip()


def to_repo_rel(fname: str, repo_root: str) -> str | None:
    """Normalize an absolute path from any worktree or main checkout to repo-relative."""
    prefix = repo_root.rstrip("/") + "/"
    if fname.startswith(prefix):
        rel = fname[len(prefix) :]
        # Strip nested worktree prefix if present (e.g. .worktrees/<branch>/crates/...)
        for marker in ("/crates/", "/xtask/", "/scripts/"):
            idx = rel.find(marker)
            if idx != -1 and (rel.startswith(".worktrees/") or rel.startswith(".local/worktrees/")):
                return rel[idx + 1 :]
        return rel
    # Also handle external worktrees (e.g. ~/.t3/worktrees/<repo>/<id>/crates/...)
    for marker in ("/crates/", "/xtask/", "/scripts/"):
        idx = fname.find(marker)
        if idx != -1 and "/worktrees/" in fname[:idx]:
            return fname[idx + 1 :]
    return None


def get_source_lines(rel_path: str, repo_root: str, git_ref: str | None) -> list[str]:
    if git_ref is not None:
        try:
            out = subprocess.check_output(
                ["git", "show", f"{git_ref}:{rel_path}"],
                cwd=repo_root,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            return out.splitlines()
        except subprocess.CalledProcessError:
            pass
    try:
        with open(os.path.join(repo_root, rel_path), "r", errors="ignore") as f:
            return f.read().splitlines()
    except OSError:
        return []


def cfg_test_line_ranges(lines: list[str]) -> list[tuple[int, int]]:
    """Return 1-indexed inclusive (start, end) line ranges of all `#[cfg(test)]` items."""
    ranges: list[tuple[int, int]] = []
    i = 0
    n = len(lines)
    while i < n:
        stripped = lines[i].strip()
        if stripped.startswith("#[cfg(test)]") or stripped.startswith("#[cfg(all(test,"):
            start = i + 1
            j = i
            depth = 0
            saw_brace = False
            while j < n:
                s = lines[j]
                for ch in s:
                    if ch == "{":
                        depth += 1
                        saw_brace = True
                    elif ch == "}":
                        depth -= 1
                if saw_brace and depth <= 0:
                    ranges.append((start, j + 1))
                    i = j + 1
                    break
                if not saw_brace and s.rstrip().endswith(";"):
                    ranges.append((start, j + 1))
                    i = j + 1
                    break
                j += 1
            else:
                ranges.append((start, n))
                i = n
        else:
            i += 1
    return ranges


def in_ranges(line: int, ranges: list[tuple[int, int]]) -> bool:
    for s, e in ranges:
        if s <= line <= e:
            return True
    return False


def is_ignored_file(fname: str) -> bool:
    return (
        "/tests/" in fname
        or "/chain-tests/" in fname
        or "/testing-utils/" in fname
        or "/macros/" in fname
        or "/build/" in fname
        or fname.endswith("/build.rs")
        or fname.endswith("_tests.rs")
        or fname.endswith("/test_helpers.rs")
    )


_HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def map_base_to_after_lines(
    rel_path: str,
    repo_root: str,
    base_ref: str | None,
    after_ref: str | None,
    base_len: int,
) -> dict[int, int]:
    """Map 1-indexed unchanged source lines from base to after via `git diff -U0`."""
    if base_ref is None:
        return {i: i for i in range(1, base_len + 1)}
    cmd = ["git", "diff", "-U0", "--no-renames", base_ref]
    if after_ref is not None:
        cmd.append(after_ref)
    cmd += ["--", rel_path]
    diff_out = subprocess.check_output(cmd, cwd=repo_root, text=True)
    if not diff_out:
        return {i: i for i in range(1, base_len + 1)}

    # Collect changed base ranges and net line delta per hunk
    hunks: list[tuple[int, int, int]] = []
    for line in diff_out.splitlines():
        m = _HUNK_RE.match(line)
        if not m:
            continue
        b_start = int(m.group(1))
        b_count = int(m.group(2)) if m.group(2) is not None else 1
        a_count = int(m.group(4)) if m.group(4) is not None else 1
        hunks.append((b_start, b_count, a_count - b_count))

    mapping: dict[int, int] = {}
    delta = 0
    h_idx = 0
    num_hunks = len(hunks)
    b = 1
    while b <= base_len:
        if h_idx < num_hunks:
            b_start, b_count, h_delta = hunks[h_idx]
            if b_count == 0 and b > b_start:
                delta += h_delta
                h_idx += 1
                continue
            if b_count > 0 and b == b_start:
                b += b_count
                delta += h_delta
                h_idx += 1
                continue
        mapping[b] = b + delta
        b += 1
    return mapping


def load_file_coverage(
    path: str, repo_root: str, git_ref: str | None
) -> dict[str, tuple[dict[int, int], list[str]]]:
    with open(path, "r") as f:
        data = json.load(f)
    files: dict[str, tuple[dict[int, int], list[str]]] = {}
    for entry in data["data"]:
        for fobj in entry["files"]:
            fname = fobj["filename"]
            if is_ignored_file(fname):
                continue
            rel = to_repo_rel(fname, repo_root)
            if rel is None:
                continue
            src_lines = get_source_lines(rel, repo_root, git_ref)
            test_ranges = cfg_test_line_ranges(src_lines)

            line_counts: dict[int, int] = {}
            for seg in fobj.get("segments", []):
                line, _col, count, has_count = seg[0], seg[1], seg[2], seg[3]
                if not has_count or in_ranges(line, test_ranges):
                    continue
                prev = line_counts.get(line)
                if prev is None or count > prev:
                    line_counts[line] = count

            files[rel] = (line_counts, src_lines)
    return files


def format_ranges(lines: list[int]) -> str:
    ranges = []
    start = prev = lines[0]
    for l in lines[1:]:
        if l == prev + 1:
            prev = l
        else:
            ranges.append(f"{start}" if start == prev else f"{start}-{prev}")
            start = prev = l
    ranges.append(f"{start}" if start == prev else f"{start}-{prev}")
    return ", ".join(ranges)


def cmd_capture(args: argparse.Namespace) -> int:
    os.makedirs(os.path.dirname(os.path.abspath(args.output)), exist_ok=True)
    cmd = ["cargo", "llvm-cov"]
    if not args.no_nextest:
        cmd.append("nextest")
    cmd += ["--package", args.package, "--json", "--output-path", args.output]
    if args.extra:
        extra = args.extra[1:] if args.extra[0] == "--" else args.extra
        cmd += extra
    print("+", " ".join(cmd), file=sys.stderr)
    return subprocess.call(cmd)


def cmd_diff(args: argparse.Namespace) -> int:
    repo_root = find_repo_root()
    base = load_file_coverage(args.baseline, repo_root, args.base_ref)
    after = load_file_coverage(args.after, repo_root, args.after_ref)

    regressions: list[tuple[str, list[int]]] = []
    for fname, (blines, bsrc) in sorted(base.items()):
        after_entry = after.get(fname)
        if after_entry is None:
            continue
        alines, _asrc = after_entry
        line_map = map_base_to_after_lines(
            fname, repo_root, args.base_ref, args.after_ref, len(bsrc)
        )
        lost = []
        for bline, bcount in sorted(blines.items()):
            if bcount <= 0:
                continue
            aline = line_map.get(bline)
            if aline is not None and alines.get(aline, 0) == 0:
                lost.append(aline)
        if lost:
            regressions.append((fname, lost))

    if not regressions:
        print("OK: 0 production line coverage regressions!")
        return 0

    print(f"REGRESSIONS in {len(regressions)} file(s):")
    total_lost = 0
    for rel, lost in regressions:
        total_lost += len(lost)
        print(f"  {rel}: {len(lost)} line(s) uncovered: {format_ranges(lost)}")
        if args.show_lines:
            src = get_source_lines(rel, repo_root, args.after_ref)
            for l in lost:
                text = src[l - 1] if 1 <= l <= len(src) else "<eof>"
                print(f"    {l:6d} | {text}")
    print(f"Total newly uncovered production lines: {total_lost}")
    return 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_cap = sub.add_parser("capture", help="Run cargo llvm-cov and export JSON")
    p_cap.add_argument("package", help="Cargo package name (-p)")
    p_cap.add_argument("output", help="Output JSON path")
    p_cap.add_argument(
        "--no-nextest",
        action="store_true",
        help="Use plain cargo test instead of nextest (avoids 60s slow timeout)",
    )
    p_cap.add_argument("extra", nargs=argparse.REMAINDER, help="Extra args after --")
    p_cap.set_defaults(func=cmd_capture)

    p_diff = sub.add_parser("diff", help="Diff production line coverage between two JSON exports")
    p_diff.add_argument("baseline", help="Baseline llvm-cov JSON")
    p_diff.add_argument("after", help="After-change llvm-cov JSON")
    p_diff.add_argument(
        "--base-ref",
        default="master",
        help="Git ref for baseline #[cfg(test)] detection (default: master)",
    )
    p_diff.add_argument(
        "--after-ref",
        default=None,
        help="Git ref for after #[cfg(test)] detection (default: working tree)",
    )
    p_diff.add_argument(
        "--show-lines",
        action="store_true",
        help="Print the source text of newly uncovered production lines",
    )
    p_diff.set_defaults(func=cmd_diff)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
