#!/usr/bin/env python3
"""Clippy ratchet: fail when any lint's count rises above a committed baseline.

Usage (from lamellar-runtime/):
  cargo clippy --lib --message-format=json [-- <extra -W flags>] > clippy.json
  python3 clippy-ratchet.py clippy.json --write lints-baseline.json   # record (first time / after a burn-down)
  python3 clippy-ratchet.py clippy.json --check lints-baseline.json   # CI: exit 1 if anything got worse

Per backend feature set (ci/local-checks.sh, steps clippy-<backend>): run clippy once with the backend's feature and
once with the default features, and count only the sites that appear with the backend:
  cargo clippy --lib --features enable-ucx --message-format=json > ucx.json
  cargo clippy --lib --message-format=json > default.json
  python3 clippy-ratchet.py ucx.json --minus default.json --check ci/clippy-baseline-ucx.json
A site is (lint, file, line). Subtracting the default run's sites leaves the backend's own modules plus any
backend-only cfg code in shared modules, so the default baseline (and fixes to shared code) never touch the
backend baselines.

Counts are per (lint, top-level module), so a fix in one module cannot hide a regression in
another. Diagnostics are de-duplicated by (lint, file, line), because macros and multiple
cfg passes report the same site several times. Only files under src/ are counted.
Python 3.6+ (no dependencies), so it runs with the system python3 on the login node.
"""
import collections
import json
import sys


def module_of(path):
    parts = path.split("/")
    # src/array/native_atomic/... and src/lamellae/<backend>/... are the units we burn down by
    if len(parts) >= 3 and parts[1] in ("array", "lamellae"):
        return "/".join(parts[:3]).replace(".rs", "")
    return "/".join(parts[:2]).replace(".rs", "")


def sites(clippy_json):
    """The de-duplicated (lint, file, line) sites under src/ in one clippy JSON run."""
    seen = set()
    with open(clippy_json) as fh:
        for line in fh:
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if msg.get("reason") != "compiler-message":
                continue
            m = msg["message"]
            code = (m.get("code") or {}).get("code")
            spans = [s for s in m.get("spans", []) if s.get("is_primary")] or m.get("spans", [])
            if not code or not spans or not spans[0]["file_name"].startswith("src/"):
                continue
            seen.add((code, spans[0]["file_name"], spans[0]["line_start"]))
    return seen


def count(clippy_json, minus=None):
    found = sites(clippy_json)
    if minus is not None:
        found -= sites(minus)
    counts = collections.Counter()
    for code, f, _ in found:
        counts["%s|%s" % (code, module_of(f))] += 1
    return counts


def main(argv):
    minus = None
    if len(argv) == 6 and argv[2] == "--minus":
        minus = argv[3]
        argv = argv[:2] + argv[4:]
    if len(argv) != 4 or argv[2] not in ("--write", "--check"):
        sys.exit(__doc__)
    now = count(argv[1], minus)
    if argv[2] == "--write":
        with open(argv[3], "w") as fh:
            json.dump(dict(sorted(now.items())), fh, indent=1)
            fh.write("\n")
        print("baseline written: %d diagnostics in %d (lint, module) cells" % (sum(now.values()), len(now)))
        return 0
    with open(argv[3]) as fh:
        base = collections.Counter(json.load(fh))
    worse = sorted((k, base[k], v) for k, v in now.items() if v > base[k])
    better = sorted((k, v, now[k]) for k, v in base.items() if now[k] < v)
    for k, b, n in worse:
        print("REGRESSION %-60s %5d -> %5d" % (k, b, n))
    for k, b, n in better:
        print("improved   %-60s %5d -> %5d" % (k, b, n))
    print("total %d -> %d" % (sum(base.values()), sum(now.values())))
    if better and not worse:
        print("Counts went down: re-run with --write to lock in the improvement.")
    return 1 if worse else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
