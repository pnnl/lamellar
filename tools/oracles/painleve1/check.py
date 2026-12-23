#!/usr/bin/env python3
"""Compare a Painleve I implementation's results with the oracle references; prints PASS/FAIL per field.

Usage:  python3 check.py RESULTS.json [--ref reference/poles.json ...] [--all] [--quiet] [--eps E]
  RESULTS.json  {"implementation": {..., "eps": <stated relative accuracy>}, "results": {case_id: {field: value}}}
  --ref         reference files (default: every reference/*.json next to this script)
  --all         every reference case must be present (missing cases count as FAIL)
  --eps         override the implementation's stated eps (also a case's own "eps", which overrides the global one)
Checks (README "Tolerances"):
  abs_eps       |got - value| <= tol_per_eps * max(eps, 1e3 u)       (complex values: modulus of the difference);
                INFO instead when that tolerance exceeds the field's vacuous_above (ill-conditioned at this eps)
  abs_eps_scaled  the same times the reported field scale_field (a scale of the cancelling terms)
  abs_eps_list  the same elementwise; an implementation may report a subset as {"index": [...], "value": [...]}
  upper         got <= tol
  info          not enforced
Exit status 0 if nothing failed, 1 otherwise. Needs only the standard library.
"""
import argparse
import glob
import json
import math
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
U = 2.0 ** -53
FLOOR = 1e3 * U


def num(x):
    if isinstance(x, dict) and "re" in x:
        return complex(float(x["re"]), float(x["im"]))
    if isinstance(x, list) and len(x) == 2 and all(isinstance(v, (int, float)) for v in x):
        return complex(x[0], x[1])
    if isinstance(x, str):
        return {"inf": math.inf, "-inf": -math.inf, "nan": math.nan}[x]
    return float(x)


def diff(a, b):
    d = abs(num(a) - num(b))
    return d if d == d else math.inf


def check_field(spec, got, eps, case_results):
    kind = spec["check"]
    if kind == "info":
        return "INFO", "not enforced"
    if got is None:
        return "MISSING", ""
    scale = max(eps, FLOOR)
    if kind == "abs_eps":
        tol = spec["tol_per_eps"] * scale
        e = diff(got, spec["value"])
        if tol > spec.get("vacuous_above", math.inf):
            return "INFO", (f"|got - ref| = {e:.2e}; tol {tol:.2e} is vacuous at this eps (conditioning: "
                            f"A = {spec['tol_per_eps'] / 10:.2e}), not enforced")
        return ("PASS" if e <= tol else "FAIL"), f"|got - ref| = {e:.2e} <= {tol:.2e}"
    if kind == "abs_eps_scaled":
        sc = case_results.get(spec["scale_field"])
        if sc is None:
            return "FAIL", f"scale field {spec['scale_field']} missing"
        tol = spec["tol_per_eps"] * scale * abs(num(sc))
        e = diff(got, spec["value"])
        return ("PASS" if e <= tol else "FAIL"), f"|got - ref| = {e:.2e} <= {tol:.2e} (scale {num(sc):.2e})"
    if kind == "abs_eps_list":
        ref, tpe = spec["value"], spec["tol_per_eps"]
        if isinstance(got, dict):
            idx, vals = got["index"], got["value"]
        else:
            idx, vals = list(range(len(got))), got
            if len(vals) != len(ref):
                return "FAIL", f"length {len(vals)} != {len(ref)}"
        worst, ratio, bad = 0.0, 0.0, []
        for i, g in zip(idx, vals):
            e = diff(g, ref[i])
            t = tpe[i] * scale
            worst, ratio = max(worst, e), max(ratio, e / t)
            if not e <= t:
                bad.append(i)
        return ("PASS" if not bad else "FAIL"), (f"{len(idx)} points, max err {worst:.2e}, max err/tol {ratio:.2g}"
                                                 + (f"; failing {bad[:8]}" if bad else ""))
    if kind == "upper":
        g = num(got)
        return ("PASS" if abs(g) <= spec["tol"] else "FAIL"), f"|{g:.3e}| <= {spec['tol']:.2e}"
    return "FAIL", f"unknown check {kind}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("results")
    ap.add_argument("--ref", nargs="*")
    ap.add_argument("--all", action="store_true")
    ap.add_argument("--quiet", action="store_true")
    ap.add_argument("--eps", type=float)
    a = ap.parse_args()
    refs = a.ref or sorted(glob.glob(os.path.join(HERE, "reference", "*.json")))
    with open(a.results) as f:
        res = json.load(f)
    impl = res.get("implementation", {})
    eps = a.eps if a.eps is not None else float(impl.get("eps", 0.0))
    print(f"implementation: {json.dumps(impl)}")
    print(f"eps = {eps:.3e} (tolerances scale with max(eps, 1e3 u = {FLOOR:.2e}))")
    got_all = res["results"]
    counts = {}
    for rf in refs:
        with open(rf) as f:
            R = json.load(f)
        for cid, case in R["cases"].items():
            cr = got_all.get(cid)
            if cr is None:
                st = "FAIL" if a.all else "SKIP"
                counts[st] = counts.get(st, 0) + 1
                if st == "FAIL" or not a.quiet:
                    print(f"{st:7s} {cid}: case not in results")
                continue
            for fname, spec in case["fields"].items():
                try:
                    st, msg = check_field(spec, cr.get(fname), float(cr.get("eps", eps)) if a.eps is None else eps, cr)
                except Exception as e:  # malformed result
                    st, msg = "FAIL", f"error {type(e).__name__}: {e}"
                if st == "MISSING":
                    st, msg = "FAIL", "field missing"
                counts[st] = counts.get(st, 0) + 1
                if not a.quiet or st == "FAIL":
                    print(f"{st:7s} {cid} {fname}: {msg}")
    print("summary: " + ", ".join(f"{k} {v}" for k, v in sorted(counts.items())))
    sys.exit(1 if counts.get("FAIL") else 0)


if __name__ == "__main__":
    main()
