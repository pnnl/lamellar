#!/usr/bin/env python3
"""Progress-rule source check for the UCX lamellae (LINT-PROG1). Run from lamellar-runtime/:

    python3 ci/prog-check.py [--verbose] [paths...]

The rule (UCX-OOB1 F1, UCX-TEARDOWN2): no PE may block without progressing UCX while an operation aimed at it may still
be unacknowledged. With AM-emulated RMA or atomics (UD between nodes, e.g. RC+UD above RC's endpoint cap, or rc_verbs
without device atomics) a peer's put, get, atomic or flush completes only when this PE runs the AM handler inside
ucp_worker_progress. So in src/lamellae/ucx* this flags:

  pmi-barrier   a PMI barrier (`<x>.barrier(true|false)`): it blocks in the process manager and progresses nothing.
                Use the backend's `progress_through_barrier` (directly or through `barrier()`/`pmi_barrier()`).
  pmi-exchange  a PMI exchange (`<pmi>.exchange()`): a fence, the same hazard.
  wait-all      a raw worker flush (`<worker>.wait_all()`): it progresses only that worker. With several workers use the
                helpers that progress all of them (`wait_all_workers`, `UcxWorld::wait_all`, `UcxAlloc::wait_rma`).
  spin          a `loop`/`while` whose body yields or spins (`yield_now`, `spin_loop`, `sleep`) but calls no progress
                (`progress*`, `wait_rma`, `wait_all`, `poll_*`, `try_progress`, `progress_blocking`).

Sites that are safe, with the reason, are listed in ci/prog-check.allow as `<file>|<fn>|<kind>  # reason`
(`<file>` relative to src/lamellae/, `<fn>` the innermost enclosing fn). Prints one `prog-check: <file>:<line> ...`
line per site not allowed and a summary; exits 1 if there is any (ci/local-checks.sh treats it as a warning for now).
"""

import os
import re
import sys

ROOT = os.path.join("src", "lamellae")
ALLOW = os.path.join("ci", "prog-check.allow")
DIRS = ("ucx_lamellae", "ucx_basic_lamellae", "ucx_common")
FILES = ("ucx_lamellae.rs", "ucx_basic_lamellae.rs", "ucx_common.rs", "ucc.rs")  # ucc.rs: the UCC OOB of both UCX backends

PATTERNS = [
    ("pmi-barrier", re.compile(r"\.\s*barrier\s*\(\s*(true|false)\s*\)")),
    ("pmi-exchange", re.compile(r"\b\w*pmi\w*\s*(\.\s*clone\s*\(\s*\))?\s*\.\s*exchange\s*\(\s*\)")),
    ("wait-all", re.compile(r"\bworker\s*\.\s*wait_all\s*\(\s*\)")),
]
SPIN = re.compile(r"\b(yield_now|spin_loop|sleep)\s*\(")
PROGRESS = re.compile(r"\b(\w*progress\w*|wait_rma|wait_all|poll_\w+)\s*\(")
LOOP_HEAD = re.compile(r"\b(loop|while)\b")
FN = re.compile(r"\bfn\s+(\w+)")


def strip(src):
    """Blank out comments, string and char literals (keeping newlines and lengths), so braces and patterns are code."""
    out = list(src)
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            for k in range(i, j):
                out[k] = " "
            i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            for k in range(i, j):
                if out[k] != "\n":
                    out[k] = " "
            i = j
        elif c == "r" and re.match(r'r#*"', src[i:i + 8]) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            m = re.match(r'r(#*)"', src[i:])
            end = src.find('"' + m.group(1), i + len(m.group(0)))
            end = n if end < 0 else end + 1 + len(m.group(1))
            for k in range(i, end):
                if out[k] != "\n":
                    out[k] = " "
            i = end
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            for k in range(i, min(j + 1, n)):
                if out[k] != "\n":
                    out[k] = " "
            i = j + 1
        elif c == "'":
            # a char literal ('x', '\n', '\u{..}'), not a lifetime ('a)
            m = re.match(r"'(\\.[^']*|[^'\\])'", src[i:i + 12])
            if m:
                for k in range(i, i + len(m.group(0))):
                    out[k] = " "
                i += len(m.group(0))
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


def scan(path, rel):
    with open(path, encoding="utf-8") as f:
        raw = f.read()
    code = strip(raw)
    line_of = []
    ln = 1
    for ch in code:
        line_of.append(ln)
        if ch == "\n":
            ln += 1
    raw_lines = raw.split("\n")

    # enclosing fn for every offset: a stack of (name, depth at which its body opened)
    fn_at = [None] * len(code)
    stack, depth, pending_fn = [], 0, None
    # loops: (start offset, body open offset, body close offset)
    loops, loop_heads, pending_loop = [], [], None
    fn_starts = {m.start(): m.group(1) for m in FN.finditer(code)}
    loop_starts = {m.start() for m in LOOP_HEAD.finditer(code)}
    i = 0
    while i < len(code):
        if i in fn_starts:
            pending_fn = fn_starts[i]
        if i in loop_starts:
            pending_loop = i
        c = code[i]
        if c == ";" and pending_fn is not None and depth == (stack[-1][1] if stack else 0):
            pending_fn = None  # a fn declaration without a body (trait method)
        if c == "{":
            depth += 1
            if pending_fn is not None:
                stack.append((pending_fn, depth))
                pending_fn = None
            if pending_loop is not None:
                loop_heads.append((pending_loop, i, depth))
                pending_loop = None
        elif c == "}":
            while loop_heads and loop_heads[-1][2] == depth:
                s, o, _ = loop_heads.pop()
                loops.append((s, o, i))
            if stack and stack[-1][1] == depth:
                stack.pop()
            depth -= 1
        fn_at[i] = stack[-1][0] if stack else None
        i += 1

    found = []
    for kind, pat in PATTERNS:
        for m in pat.finditer(code):
            found.append((line_of[m.start()], fn_at[m.start()], kind))
    for s, o, e in loops:
        body = code[o:e]
        if SPIN.search(body) and not PROGRESS.search(body):
            found.append((line_of[s], fn_at[s], "spin"))
    return [(rel, ln, fn or "-", kind, raw_lines[ln - 1].strip()) for ln, fn, kind in sorted(found)]


def files(paths):
    if paths:
        for p in paths:
            yield p, os.path.relpath(p, ROOT)
        return
    for d in DIRS:
        for base, _, names in sorted(os.walk(os.path.join(ROOT, d))):
            for name in sorted(names):
                if name.endswith(".rs"):
                    p = os.path.join(base, name)
                    yield p, os.path.relpath(p, ROOT)
    for f in FILES:
        p = os.path.join(ROOT, f)
        if os.path.exists(p):
            yield p, f


def load_allow():
    allow = {}
    if not os.path.exists(ALLOW):
        return allow
    with open(ALLOW, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            entry = line.split("#", 1)[0].strip()
            if not entry:
                continue
            parts = [p.strip() for p in entry.split("|")]
            if len(parts) != 3:
                sys.exit(f"{ALLOW}:{n}: expected <file>|<fn>|<kind>: {line.rstrip()}")
            allow[tuple(parts)] = 0
    return allow


def main(argv):
    verbose = "--verbose" in argv
    paths = [a for a in argv if not a.startswith("--")]
    allow = load_allow()
    bad, ok = [], []
    for path, rel in files(paths):
        for rel_, ln, fn, kind, text in scan(path, rel):
            key = (rel_, fn, kind)
            if key in allow:
                allow[key] += 1
                ok.append((rel_, ln, fn, kind, text))
            else:
                bad.append((rel_, ln, fn, kind, text))
    for rel, ln, fn, kind, text in bad:
        print(f"prog-check: {ROOT}/{rel}:{ln}: {kind} in fn {fn}: {text}")
    if verbose:
        for rel, ln, fn, kind, text in ok:
            print(f"prog-check: allowed {ROOT}/{rel}:{ln}: {kind} in fn {fn}")
    stale = [k for k, v in allow.items() if v == 0] if not paths else []
    for k in stale:
        print(f"prog-check: allow-list entry matches nothing (remove it): {'|'.join(k)}")
    print(f"prog-check: {len(bad)} site(s) not routed through a progressing helper, {len(ok)} allowed, {len(stale)} stale allow entries")
    return 1 if bad or stale else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
