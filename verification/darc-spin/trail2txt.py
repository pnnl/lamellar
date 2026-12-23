#!/usr/bin/env python3
"""Turn a SPIN trail of darc.pml (or lock.pml) into a readable trace: one line per step with the PE, the task and
the action (the comment or macro of the d_step option that ran), followed by the global variables it changed.

    spin <the -D flags of the run> -t -p -g -l <model.pml> | python3 -I trail2txt.py <model.pml> [N]

Reads the replay on stdin; the model file is used to name the steps (by source line).
"""
import re
import sys


def labels(model_path):
    """source line -> a short name for the d_step option that starts there"""
    lines = open(model_path).read().split("\n")
    out = {}
    comment, comment_line = "", -9
    for i, l in enumerate(lines, 1):
        c = re.match(r"\s*/\*\s*(.*?)\s*(\*/|$)", l)
        if c and c.group(1):
            comment, comment_line = c.group(1), i
            continue
        m = re.match(r"\s*(FORQ\((\w+)|(H\w+|D\w+|LSTEP)\(|::\s*d_step|::\s*atomic)", l)
        if m:
            if m.group(2):
                out[i] = m.group(2)
            elif m.group(3):
                out[i] = m.group(3)
            elif comment_line == i - 1:
                out[i] = comment.split(".  code")[0][:70]
            else:
                g = re.search(r"pc\[p\] == (\w+)", l)
                out[i] = g.group(1) if g else l.strip()[:70]
    return out


PCS = {0: "Idle", 1: "CvStart", 2: "BAwaitAll", 3: "BWaitThr0", 4: "BSendFin0", 5: "BWaitOrig", 6: "BBar0W",
       7: "BWaitThr", 8: "BSendFin", 9: "BBar1W", 10: "BBar2W", 11: "BBar3W", 12: "BBar4W", 13: "BBar5W",
       14: "BBarFW", 15: "BWaitState", 16: "BLastBarW", 17: "BRWait", 19: "CvSwap", 20: "CvBarW",
       21: "DWaitDropped", 22: "DInvalidate", 23: "DWaitCounts", 24: "Done"}
MODES = {0: "Darc", 1: "GlobalRw", 2: "Dropping", 3: "Dropped", 4: "RestartDrop"}
MAINS = {0: "Start", 1: "Start(downgraded)", 2: "Converting", 3: "Converted", 4: "LockWait(R)", 5: "LockWait(W)",
         6: "Locked(R)", 7: "Locked(W)", 8: "Unlocked", 9: "Idle", 10: "Done"}
PAIRS = ("ref_cnt", "total_ref", "mode", "mode_ref", "mode_bar", "b_prev", "b_oldref")


def pretty(name, val, n):
    m = re.match(r"(\w+)\[(\d+)\]$", name)
    base, idx = (m.group(1), int(m.group(2))) if m else (name, None)
    if base in PAIRS and idx is not None and n:
        name = f"{base}[{idx // n}][{idx % n}]"
    if base == "pc":
        return f"{name}={PCS.get(val, val)}"
    if base in ("mode", "b_target", "b_orig"):
        return f"{name}={MODES.get(val, val)}"
    if base == "main":
        return f"{name}={MAINS.get(val, val)}"
    return f"{name}={val}"


def main():
    model = sys.argv[1]
    n = int(sys.argv[2]) if len(sys.argv) > 2 else 0
    names = labels(model)
    procs = {}
    step_re = re.compile(r"^\s*(\d+):\s+proc\s+(\d+)\s+\((\w+):\d+\)\s+\S+?:(\d+)\s")
    var_re = re.compile(r"^\t\t(\S+) = (-?\d+)$")
    state, prev = {}, {}
    cur_step, cur_head = None, None
    out = []

    def flush():
        if cur_head is None:
            return
        changed = [pretty(k, v, n) for k, v in sorted(state.items())
                   if prev.get(k, 0) != v and not re.match(r"h[a-z]*$|reported", k)]
        out.append(cur_head + ("\n      " + " ".join(changed) if changed else ""))
        prev.update(state)

    for line in sys.stdin:
        line = line.rstrip("\n")
        if line.startswith("spin: trail ends"):
            break
        if "START OF CYCLE" in line:
            flush()
            cur_head = None
            out.append("  ---- start of the cycle (repeats forever) ----")
            continue
        m = step_re.match(line)
        if m:
            step, pid, pname, src = int(m.group(1)), int(m.group(2)), m.group(3), int(m.group(4))
            if step != cur_step or pid != procs.get("last"):
                flush()
                cur_step = step
                procs["last"] = pid
                if pname == "init":
                    cur_head = None
                    continue
                # the PE of a per-PE process: pids 1, 2, 3 are PE 0's User, Coll, Net (darc.pml)
                pe = (pid - 1) // 3 if model.endswith("darc.pml") and pname in ("User", "Coll", "Net") else None
                what = names.get(src, f"line {src}")
                cur_head = f"{step:4}. {pname}" + (f"(PE{pe})" if pe is not None else f"(pid {pid})") + f": {what}"
            continue
        v = var_re.match(line)
        if v:
            state[v.group(1)] = int(v.group(2))
    flush()
    print("\n".join(out))


if __name__ == "__main__":
    main()
