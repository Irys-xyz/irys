#!/usr/bin/env python3
"""Capture and diff production line + region coverage via `cargo llvm-cov --json`.

Designed for refactoring and test-trimming workflows where cuts must not reduce
production code coverage. Checks three layers while ignoring test files, build
scripts, proc-macro crates, and brace-balanced `#[cfg(test)]` blocks:

  1. Production lines: any line dropping from covered (>0) to uncovered (0).
  2. Code regions: any `(line_start, col_start, line_end, col_end)` region
     dropping from >0 to 0 (catches `&&`/`||`/`?`/single-line `if`/`match` arms).
  3. Function/macro regions: per normalized function symbol in `data[].functions[]`,
     catches dropped covered-region counts inside `#[derive(...)]` and `macro_rules!`
     expansions whose generated code shares a single source line.

Examples:
  scripts/util/llvm-cov-diff.py capture irys-database /tmp/db.base.json
  scripts/util/llvm-cov-diff.py capture --no-nextest irys-data-tree /tmp/dt.after.json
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

_HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
# Rust v0 / legacy mangled crate disambiguator hashes (so symbols match across builds)
_CRATE_HASH_RE = re.compile(r"Cs[A-Za-z0-9]{11,13}_|17h[0-9a-f]{16}E")


def find_repo_roots() -> tuple[str, str]:
    """Return (worktree_root, main_repo_root)."""
    toplevel = subprocess.check_output(
        ["git", "rev-parse", "--show-toplevel"], text=True
    ).strip()
    common_git = subprocess.check_output(
        ["git", "rev-parse", "--git-common-dir"], text=True
    ).strip()
    common_abs = os.path.abspath(os.path.join(toplevel, common_git))
    main_root = os.path.dirname(common_abs) if os.path.basename(common_abs) == ".git" else toplevel
    return toplevel, main_root


def to_repo_rel(fname: str, repo_root: str, main_root: str) -> str | None:
    """Normalize an absolute path from any worktree or main checkout to repo-relative."""
    for root in (repo_root, main_root):
        prefix = root.rstrip("/") + "/"
        if fname.startswith(prefix):
            rel = fname[len(prefix) :]
            for marker in ("/crates/", "/xtask/", "/scripts/"):
                idx = rel.find(marker)
                if idx != -1 and (
                    rel.startswith(".worktrees/") or rel.startswith(".local/worktrees/")
                ):
                    return rel[idx + 1 :]
            return rel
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


def normalize_fn_name(name: str) -> str:
    return _CRATE_HASH_RE.sub("CsHASH_", name)


def load_coverage(
    path: str, repo_root: str, main_root: str, git_ref: str | None, check_regions: bool
):
    with open(path, "r") as f:
        data = json.load(f)

    files: dict[str, tuple[dict[int, int], list[str], list[tuple[int, int]]]] = {}
    for entry in data["data"]:
        for fobj in entry["files"]:
            fname = fobj["filename"]
            if is_ignored_file(fname):
                continue
            rel = to_repo_rel(fname, repo_root, main_root)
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

            files[rel] = (line_counts, src_lines, test_ranges)

    # Per-file code regions and per-function region-coverage sets
    file_regions: dict[str, dict[tuple[int, int, int, int], int]] = {}
    fn_regions: dict[tuple[str, str], tuple[int, list[bool]]] = {}

    if check_regions:
        for entry in data["data"]:
            for fn in entry.get("functions", []):
                fnames = fn.get("filenames", [])
                if not fnames:
                    continue
                primary_raw = fnames[0]
                if is_ignored_file(primary_raw):
                    continue
                primary_rel = to_repo_rel(primary_raw, repo_root, main_root)
                if primary_rel is None or primary_rel not in files:
                    continue
                _, _, primary_test_ranges = files[primary_rel]

                # Map all filenames in this function to repo-relative
                rel_by_id: dict[int, tuple[str, list[tuple[int, int]]]] = {}
                for idx, raw in enumerate(fnames):
                    if is_ignored_file(raw):
                        continue
                    r = to_repo_rel(raw, repo_root, main_root)
                    if r is not None and r in files:
                        rel_by_id[idx] = (r, files[r][2])

                regions = fn.get("regions", [])
                if not regions:
                    continue
                first_line = regions[0][0]
                if in_ranges(first_line, primary_test_ranges):
                    continue

                code_hits: list[bool] = []
                for reg in regions:
                    # [line_start, col_start, line_end, col_end, count, file_id, expanded_file_id, kind]
                    if len(reg) >= 8 and reg[7] != 0:
                        continue
                    l1, c1, l2, c2, count, fid = (
                        reg[0],
                        reg[1],
                        reg[2],
                        reg[3],
                        reg[4],
                        reg[5],
                    )
                    hit = count > 0
                    code_hits.append(hit)
                    if fid in rel_by_id:
                        rpath, tranges = rel_by_id[fid]
                        if not in_ranges(l1, tranges):
                            rmap = file_regions.setdefault(rpath, {})
                            key = (l1, c1, l2, c2)
                            prev = rmap.get(key)
                            if prev is None or count > prev:
                                rmap[key] = count

                if code_hits:
                    fn_key = (primary_rel, normalize_fn_name(fn["name"]))
                    prev_fn = fn_regions.get(fn_key)
                    if prev_fn is None:
                        fn_regions[fn_key] = (first_line, code_hits)
                    else:
                        prev_line, prev_hits = prev_fn
                        if len(prev_hits) == len(code_hits):
                            merged = [a or b for a, b in zip(prev_hits, code_hits)]
                            fn_regions[fn_key] = (min(prev_line, first_line), merged)

    return files, file_regions, fn_regions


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
    repo_root, main_root = find_repo_roots()
    check_regions = not args.lines_only
    base_files, base_regions, base_fns = load_coverage(
        args.baseline, repo_root, main_root, args.base_ref, check_regions
    )
    after_files, after_regions, after_fns = load_coverage(
        args.after, repo_root, main_root, args.after_ref, check_regions
    )
    if not base_files or not after_files:
        print(
            f"ERROR: empty file set (base={len(base_files)}, after={len(after_files)})",
            file=sys.stderr,
        )
        return 2

    line_maps: dict[str, dict[int, int]] = {}
    line_regs: list[tuple[str, list[int]]] = []
    for rel, (blines, bsrc, _) in sorted(base_files.items()):
        after_entry = after_files.get(rel)
        if after_entry is None:
            continue
        alines, _, _ = after_entry
        lmap = map_base_to_after_lines(
            rel, repo_root, args.base_ref, args.after_ref, len(bsrc)
        )
        line_maps[rel] = lmap
        lost = []
        for bline, bcount in sorted(blines.items()):
            if bcount <= 0:
                continue
            aline = lmap.get(bline)
            if aline is not None and alines.get(aline, 0) == 0:
                lost.append(aline)
        if lost:
            line_regs.append((rel, lost))

    region_regs: list[tuple[str, list[tuple[int, int, int, int]]]] = []
    fn_regs: list[tuple[str, int, str, int, int]] = []
    if check_regions:
        for rel, brmap in sorted(base_regions.items()):
            armap = after_regions.get(rel)
            lmap = line_maps.get(rel)
            if armap is None or lmap is None:
                continue
            lost_regs = []
            for (l1, c1, l2, c2), bcount in sorted(brmap.items()):
                if bcount <= 0:
                    continue
                al1 = lmap.get(l1)
                al2 = lmap.get(l2)
                if al1 is not None and al2 is not None:
                    if armap.get((al1, c1, al2, c2), 0) == 0:
                        lost_regs.append((al1, c1, al2, c2))
            if lost_regs:
                region_regs.append((rel, lost_regs))

        for (rel, fn_name), (bline, bhits) in sorted(base_fns.items()):
            after_fn = after_fns.get((rel, fn_name))
            if after_fn is None:
                continue
            aline, ahits = after_fn
            if len(bhits) != len(ahits):
                continue
            dropped = sum(1 for b, a in zip(bhits, ahits) if b and not a)
            if dropped > 0:
                fn_regs.append((rel, aline, fn_name, dropped, len(bhits)))

    if not line_regs and not region_regs and not fn_regs:
        mode = "line" if args.lines_only else "line + region + macro-function"
        print(f"OK: 0 production {mode} coverage regressions!")
        return 0

    if line_regs:
        print(f"LINE REGRESSIONS in {len(line_regs)} file(s):")
        total_lost = 0
        for rel, lost in line_regs:
            total_lost += len(lost)
            print(f"  {rel}: {len(lost)} line(s) uncovered: {format_ranges(lost)}")
            if args.show_lines:
                src = get_source_lines(rel, repo_root, args.after_ref)
                for l in lost:
                    text = src[l - 1] if 1 <= l <= len(src) else "<eof>"
                    print(f"    {l:6d} | {text}")
        print(f"Total newly uncovered production lines: {total_lost}")

    if region_regs:
        print(f"REGION REGRESSIONS in {len(region_regs)} file(s):")
        total_r = 0
        for rel, lost_regs in region_regs:
            total_r += len(lost_regs)
            spans = ", ".join(
                f"{l1}:{c1}-{l2}:{c2}" for (l1, c1, l2, c2) in lost_regs[:12]
            )
            extra = f" (+{len(lost_regs) - 12} more)" if len(lost_regs) > 12 else ""
            print(f"  {rel}: {len(lost_regs)} region(s) uncovered: {spans}{extra}")
        print(f"Total newly uncovered production regions: {total_r}")

    if fn_regs:
        print(f"FUNCTION/MACRO REGION REGRESSIONS in {len(fn_regs)} symbol(s):")
        for rel, aline, fn_name, dropped, total in fn_regs[:25]:
            short = fn_name if len(fn_name) <= 90 else fn_name[:87] + "..."
            print(f"  {rel}:{aline} ({dropped}/{total} regions lost): {short}")
        if len(fn_regs) > 25:
            print(f"  ... (+{len(fn_regs) - 25} more symbols)")

    return 1


def cmd_summary(args: argparse.Namespace) -> int:
    import datetime

    repo_root, main_root = find_repo_roots()
    files, file_regions, fn_regions = load_coverage(
        args.report, repo_root, main_root, args.ref, check_regions=True
    )

    total_lines = sum(len(lines) for lines, _, _ in files.values())
    covered_lines = sum(
        sum(1 for c in lines.values() if c > 0) for lines, _, _ in files.values()
    )
    total_regions = sum(len(rmap) for rmap in file_regions.values())
    covered_regions = sum(
        sum(1 for c in rmap.values() if c > 0) for rmap in file_regions.values()
    )
    total_fn_regions = sum(len(hits) for _, hits in fn_regions.values())
    covered_fn_regions = sum(
        sum(1 for h in hits if h) for _, hits in fn_regions.values()
    )
    total_functions = len(fn_regions)
    covered_functions = sum(1 for _, hits in fn_regions.values() if any(hits))

    line_pct = (covered_lines / total_lines * 100) if total_lines else 0.0
    region_pct = (covered_regions / total_regions * 100) if total_regions else 0.0
    fn_region_pct = (
        (covered_fn_regions / total_fn_regions * 100) if total_fn_regions else 0.0
    )
    fn_pct = (covered_functions / total_functions * 100) if total_functions else 0.0

    entry = {
        "date": datetime.datetime.now(datetime.timezone.utc).strftime(
            "%Y-%m-%dT%H:%M:%SZ"
        ),
        "commit": (args.commit or "")[:12],
        "total_lines": total_lines,
        "covered_lines": covered_lines,
        "percentage": round(line_pct, 2),
        "total_regions": total_regions,
        "covered_regions": covered_regions,
        "region_percentage": round(region_pct, 2),
        "total_fn_regions": total_fn_regions,
        "covered_fn_regions": covered_fn_regions,
        "fn_region_percentage": round(fn_region_pct, 2),
        "total_functions": total_functions,
        "covered_functions": covered_functions,
        "function_percentage": round(fn_pct, 2),
    }

    history = []
    if args.history and os.path.exists(args.history):
        try:
            with open(args.history, "r") as f:
                history = json.load(f)
        except (json.JSONDecodeError, ValueError):
            history = []

    history.append(entry)
    history = history[-100:]

    if args.output:
        os.makedirs(os.path.dirname(os.path.abspath(args.output)), exist_ok=True)
        with open(args.output, "w") as f:
            json.dump(history, f, indent=2)

    print(
        f"Lines:     {covered_lines}/{total_lines} ({line_pct:.2f}%)"
    )
    print(
        f"Regions:   {covered_regions}/{total_regions} ({region_pct:.2f}%)"
    )
    print(
        f"FnRegions: {covered_fn_regions}/{total_fn_regions} ({fn_region_pct:.2f}%) "
        f"[includes derive/macro expansions]"
    )
    print(
        f"Functions: {covered_functions}/{total_functions} ({fn_pct:.2f}%)"
    )
    if len(history) > 1:
        prev = history[-2]
        ldelta = line_pct - prev.get("percentage", 0.0)
        lsign = "+" if ldelta >= 0 else ""
        print(
            f"Line delta:   {lsign}{ldelta:.2f}% (previous: {prev.get('percentage', 0.0):.2f}%)"
        )
        if "region_percentage" in prev:
            rdelta = region_pct - prev["region_percentage"]
            rsign = "+" if rdelta >= 0 else ""
            print(
                f"Region delta: {rsign}{rdelta:.2f}% (previous: {prev['region_percentage']:.2f}%)"
            )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_cap = sub.add_parser("capture", help="Run cargo llvm-cov and export JSON")
    p_cap.add_argument(
        "--no-nextest",
        action="store_true",
        help="Use plain cargo test instead of nextest (avoids 60s slow timeout)",
    )
    p_cap.add_argument("package", help="Cargo package name (-p)")
    p_cap.add_argument("output", help="Output JSON path")
    p_cap.add_argument("extra", nargs=argparse.REMAINDER, help="Extra args after --")
    p_cap.set_defaults(func=cmd_capture)

    p_diff = sub.add_parser(
        "diff",
        help="Diff production line + region + macro-function coverage between two JSON exports",
    )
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
    p_diff.add_argument(
        "--lines-only",
        action="store_true",
        help="Check only line coverage (skip per-function/macro region diffing)",
    )
    p_diff.set_defaults(func=cmd_diff)

    p_sum = sub.add_parser(
        "summary",
        help="Summarize production line + region + macro-function coverage (and update history.json)",
    )
    p_sum.add_argument("report", help="llvm-cov JSON report path")
    p_sum.add_argument(
        "--ref",
        default=None,
        help="Git ref for #[cfg(test)] detection (default: working tree)",
    )
    p_sum.add_argument("--commit", default="", help="Commit SHA to record in history")
    p_sum.add_argument("--history", default=None, help="Previous history.json to append to")
    p_sum.add_argument("--output", default=None, help="Output history.json path")
    p_sum.set_defaults(func=cmd_summary)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
