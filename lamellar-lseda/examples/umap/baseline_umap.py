#!/usr/bin/env python3
"""umap-learn baselines for lamellar-lseda (examples/umap).

Runs the released umap-learn (pinned in examples/requirements.txt) on a dataset with both pipelines:

  compat : UMAP(compatibility_layout=True,  init="spectral",  optimizer="compatibility")   (the 0.5.x algorithm)
  v06    : UMAP(compatibility_layout=False, init="recursive", optimizer="adam")             (the 0.6 pipeline)

The real `UMAP.fit` code path is timed stage by stage by wrapping the module-level functions it calls
(`nearest_neighbors`, `fuzzy_simplicial_set`, `optimize_layout_euclidean`); "setup+init" is the time between the end
of the fuzzy set and the start of the layout (pruning, epochs per sample, initialization, rescaling). The wrappers
also export the inputs our Rust stages are fed with (`--knn-from`, the agreement checks):

  <out>/<tag>-knn.npz      indices (int32, n x k, self in column 0), dists (float32)
  <out>/<tag>-fuzzy.npz    sigmas, rhos (float32), graph CSR (indptr int64, indices int32, data float32), before pruning
  <out>/<tag>-init.npy     the initialization as passed to the layout (float32, after the pipeline's rescaling)
  <out>/<tag>-emb.npy      the embedding
  <out>/<tag>.json         record: versions, numba settings, per-stage seconds, metrics, checksums

Nothing here is copied from umap-learn; it only calls the package. Usage:

  baseline_umap.py main  --data X.npy --name mnist --out DIR [--spread 5] [--metrics-sample 5000]
  baseline_umap.py sweep --data X.npy --name mnist [--reps 1]         (one configuration per process, set by the
                                                                       environment; prints one SWEEP JSON line)
  baseline_umap.py metrics --data X.npy --emb E.npy [--knn K.npz] [--sample S]
  baseline_umap.py compare --data X.npy [--sample S] E1.npy E2.npy ...
"""

import argparse
import hashlib
import json
import os
import platform
import sys
import time

import numpy as np


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 22), b""):
            h.update(chunk)
    return h.hexdigest()


def load_x(path):
    x = np.load(path, mmap_mode="r")
    return np.ascontiguousarray(x, dtype=np.float32)


# ---------------------------------------------------------------------------------------------------- metrics
# Same definitions as lamellar-lseda's `metrics` module (Venna & Kaski trustworthiness and continuity; kNN
# preservation; kNN recall), evaluated on a seeded sample of S query points against all n points (exact ranks).


def sample_queries(n, s):
    """floor(j n / s), j < s: the same rule as lamellar-lseda's metrics::sample_queries."""
    if s >= n:
        return np.arange(n)
    return (np.arange(s, dtype=np.int64) * n) // s


def _sqd_rows(a, q):
    """Squared euclidean distances from rows q of a to all rows of a (float64 accumulation)."""
    aq = a[q].astype(np.float64)
    an = (a.astype(np.float64) ** 2).sum(1)
    d = an[None, :] + (aq ** 2).sum(1)[:, None] - 2.0 * aq @ a.astype(np.float64).T
    np.maximum(d, 0.0, out=d)
    return d


def _topk(d, k):
    """Indices of the k smallest entries of each row, ascending (ties by index)."""
    part = np.argpartition(d, k, axis=1)[:, :k]
    rows = np.arange(d.shape[0])[:, None]
    order = np.lexsort((part, d[rows, part]), axis=1)
    return part[rows, order]


def embedding_metrics(x, emb, q, ks=(10, 15), knn_idx=None, chunk=250):
    n = x.shape[0]
    out = {f"trust_{k}": 0.0 for k in ks}
    out.update({f"cont_{k}": 0.0 for k in ks})
    out.update({f"knnp_{k}": 0.0 for k in ks})
    kmax = max(ks)
    recall_hits = 0
    for c0 in range(0, len(q), chunk):
        qc = q[c0:c0 + chunk]
        dx = _sqd_rows(x, qc)
        de = _sqd_rows(emb, qc)
        dx[np.arange(len(qc)), qc] = np.inf
        de[np.arange(len(qc)), qc] = np.inf
        nx = _topk(dx, kmax)
        ne = _topk(de, kmax)
        for r in range(len(qc)):
            for k in ks:
                sx, se = set(nx[r, :k].tolist()), set(ne[r, :k].tolist())
                u = se - sx  # in the embedding neighbourhood, not in the input one
                if u:
                    dr = dx[r]
                    out[f"trust_{k}"] += sum(int((dr < dr[j]).sum()) + 1 - k for j in u)
                v = sx - se
                if v:
                    er = de[r]
                    out[f"cont_{k}"] += sum(int((er < er[j]).sum()) + 1 - k for j in v)
                out[f"knnp_{k}"] += len(sx & se) / k
            if knn_idx is not None:
                kk = knn_idx.shape[1] - 1
                recall_hits += len(set(nx[r, :kk].tolist()) & set(knn_idx[qc[r], 1:].tolist()))
    s = len(q)
    for k in ks:
        norm = 2.0 / (s * k * (2.0 * n - 3.0 * k - 1.0))
        out[f"trust_{k}"] = 1.0 - norm * out[f"trust_{k}"]
        out[f"cont_{k}"] = 1.0 - norm * out[f"cont_{k}"]
        out[f"knnp_{k}"] /= s
    if knn_idx is not None:
        out["knn_recall"] = recall_hits / (s * (knn_idx.shape[1] - 1))
    out["metrics_sample"] = int(s)
    return out


# ---------------------------------------------------------------------------------------------------- staging


class Stages:
    """Wraps umap-learn's module-level stage functions to time them inside the real fit path and keep their I/O."""

    def __init__(self):
        import umap.umap_ as uu

        self.uu = uu
        self.orig = {k: getattr(uu, k) for k in ("nearest_neighbors", "fuzzy_simplicial_set", "optimize_layout_euclidean")}
        self.reset()
        uu.nearest_neighbors = self._wrap_nn
        uu.fuzzy_simplicial_set = self._wrap_fuzzy
        uu.optimize_layout_euclidean = self._wrap_layout

    def reset(self):
        self.t = {"knn": 0.0, "fuzzy": 0.0, "setup_init": 0.0, "layout": 0.0}
        self.io = {}
        self._depth_nn = 0.0
        self._fuzzy_end = None

    def _wrap_nn(self, *a, **kw):
        t0 = time.perf_counter()
        r = self.orig["nearest_neighbors"](*a, **kw)
        dt = time.perf_counter() - t0
        self.t["knn"] += dt
        self._depth_nn += dt
        self.io["knn"] = (np.asarray(r[0]), np.asarray(r[1]))
        return r

    def _wrap_fuzzy(self, *a, **kw):
        nn0 = self._depth_nn
        t0 = time.perf_counter()
        r = self.orig["fuzzy_simplicial_set"](*a, **kw)
        dt = time.perf_counter() - t0
        self.t["fuzzy"] += dt - (self._depth_nn - nn0)
        # copy: the layout setup prunes small weights of this matrix in place (explicit zeros)
        self.io["fuzzy"] = (r[0].copy(), r[1], r[2])
        self._fuzzy_end = time.perf_counter()
        return r

    def _wrap_layout(self, head_embedding, *a, **kw):
        t0 = time.perf_counter()
        if self._fuzzy_end is not None:
            self.t["setup_init"] += t0 - self._fuzzy_end
        self.io["init"] = np.array(head_embedding, copy=True)
        # optimize_layout_euclidean(head, tail, head_idx, tail_idx, n_epochs, ...): head is the first argument
        self.io["n_epochs"] = kw.get("n_epochs", a[3] if len(a) > 3 else None)
        r = self.orig["optimize_layout_euclidean"](head_embedding, *a, **kw)
        self.t["layout"] += time.perf_counter() - t0
        return r


PIPELINES = {
    "compat": dict(compatibility_layout=True, init="spectral", optimizer="compatibility"),
    "v06": dict(compatibility_layout=False, init="recursive", optimizer="adam"),
}

FIXED = dict(n_neighbors=15, n_components=2, min_dist=0.1, spread=1.0, metric="euclidean", learning_rate=1.0,
             negative_sample_rate=5, repulsion_strength=1.0, set_op_mix_ratio=1.0, local_connectivity=1.0,
             low_memory=True, n_jobs=-1)


def numba_settings():
    import numba

    try:
        layer = numba.threading_layer()
    except Exception:  # noqa: BLE001 - only known after the first parallel call
        layer = "unknown"
    keys = ("NUMBA_NUM_THREADS", "NUMBA_THREADING_LAYER", "NUMBA_OPT", "NUMBA_CPU_NAME", "NUMBA_CACHE_DIR",
            "OMP_PROC_BIND", "OMP_PLACES", "OMP_NUM_THREADS")
    return {"numba_num_threads": numba.get_num_threads(), "threading_layer": layer,
            "env": {k: os.environ.get(k) for k in keys if os.environ.get(k) is not None},
            "fastmath": "package-fixed FASTMATH_FLAGS (not exposed by umap-learn)"}


def versions():
    import numba, pynndescent, scipy, sklearn, umap

    return {"python": platform.python_version(), "umap-learn": umap.__version__,
            "pynndescent": getattr(pynndescent, "__version__", "0.8.2"), "numba": numba.__version__,
            "numpy": np.__version__, "scipy": scipy.__version__, "scikit-learn": sklearn.__version__,
            "host": platform.node(), "cpu_count": os.cpu_count()}


def fit_once(st, x, pipe, random_state=None, init=None, precomputed_knn=None, n_epochs=None):
    import umap

    st.reset()
    kw = dict(FIXED)
    kw.update(PIPELINES[pipe])
    if init is not None:
        kw["init"] = init
    if precomputed_knn is not None:
        kw["precomputed_knn"] = precomputed_knn
    kw["random_state"] = random_state
    kw["n_epochs"] = n_epochs
    t0 = time.perf_counter()
    m = umap.UMAP(**kw)
    emb = m.fit_transform(x)
    total = time.perf_counter() - t0
    rec = {k: round(v, 4) for k, v in st.t.items()}
    rec["total"] = round(total, 4)
    rec["n_epochs_resolved"] = 500 if x.shape[0] <= 10000 else 200
    rec["n_epochs_passed_to_layout"] = st.io.get("n_epochs")
    rec["a"], rec["b"] = float(m._a), float(m._b)
    return emb.astype(np.float32), rec


def export(out, tag, st, emb):
    if "knn" in st.io:
        idx, dist = st.io["knn"]
        np.savez(os.path.join(out, f"{tag}-knn.npz"), indices=idx.astype(np.int32), dists=dist.astype(np.float32))
    if "fuzzy" in st.io:
        g, sig, rho = st.io["fuzzy"]
        g = g.tocsr()
        g.sort_indices()
        np.savez(os.path.join(out, f"{tag}-fuzzy.npz"), sigmas=np.asarray(sig, np.float32), rhos=np.asarray(rho, np.float32),
                 indptr=g.indptr.astype(np.int64), indices=g.indices.astype(np.int32), data=g.data.astype(np.float32))
    if "init" in st.io:
        np.save(os.path.join(out, f"{tag}-init.npy"), st.io["init"].astype(np.float32))
    np.save(os.path.join(out, f"{tag}-emb.npy"), emb)


def cmd_main(a):
    import numba

    os.makedirs(a.out, exist_ok=True)
    x = load_x(a.data)
    n = x.shape[0]
    q = sample_queries(n, a.metrics_sample)
    st = Stages()
    rec = {"dataset": a.name, "data_sha256": sha256_file(a.data), "n": n, "d": int(x.shape[1]), "versions": versions(),
           "params": FIXED, "pipelines": PIPELINES, "runs": []}
    # warm-up: compile every kernel of both pipelines on a subset (excluded from timings)
    tw = time.perf_counter()
    for pipe in PIPELINES:
        fit_once(st, x[:5000], pipe)
    rec["warmup_seconds"] = round(time.perf_counter() - tw, 2)
    rec["numba"] = numba_settings()
    knn_of = {}
    for pipe in PIPELINES:
        emb, r = fit_once(st, x, pipe)
        tag = f"{a.name}-{pipe}"
        export(a.out, tag, st, emb)
        knn_of[pipe] = st.io["knn"]
        r.update({"kind": "full", "pipeline": pipe, "seed": None, "tag": tag})
        r.update(embedding_metrics(x, emb, q, knn_idx=st.io["knn"][0]))
        rec["runs"].append(r)
        print(json.dumps(r), flush=True)
    # layout spreads: the reference's own run-to-run variation, on the exported kNN (kNN stage skipped)
    kc = knn_of["compat"]
    spec_init = np.load(os.path.join(a.out, f"{a.name}-compat-init.npy"))
    kinds = [("compat-random", "compat", "random", None), ("compat-given", "compat", spec_init, None),
             ("v06", "v06", None, "seeded")]
    for kind, pipe, init, seeded in kinds:
        for s in range(a.spread):
            rs = 1000 + s if seeded else None
            knn = kc if pipe == "compat" else knn_of["v06"]
            emb, r = fit_once(st, x, pipe, random_state=rs, init=init, precomputed_knn=(knn[0], knn[1], None))
            if s == 0:
                np.save(os.path.join(a.out, f"{a.name}-{kind}-emb0.npy"), emb)
            r.update({"kind": kind, "pipeline": pipe, "seed": rs, "rep": s})
            r.update(embedding_metrics(x, emb, q))
            rec["runs"].append(r)
            print(json.dumps(r), flush=True)
    # one seeded compat run: umap-learn then forces n_jobs=1 (the reproducible but serial layout)
    if a.seeded_compat:
        emb, r = fit_once(st, x, "compat", random_state=42, init="random", precomputed_knn=(kc[0], kc[1], None))
        r.update({"kind": "compat-random-seeded-serial", "pipeline": "compat", "seed": 42})
        r.update(embedding_metrics(x, emb, q))
        rec["runs"].append(r)
        print(json.dumps(r), flush=True)
    rec["numba_threads_used"] = numba.get_num_threads()
    with open(os.path.join(a.out, f"{a.name}.json"), "w") as f:
        json.dump(rec, f, indent=1)


def cmd_sweep(a):
    """One configuration (set by the environment): warm-up, then one timed full fit per pipeline."""
    x = load_x(a.data)
    st = Stages()
    tw = time.perf_counter()
    for pipe in PIPELINES:
        fit_once(st, x[:5000], pipe)
    out = {"dataset": a.name, "warmup_seconds": round(time.perf_counter() - tw, 2), "numba": numba_settings(), "runs": []}
    for pipe in PIPELINES:
        for rep in range(a.reps):
            _, r = fit_once(st, x, pipe)
            r.update({"pipeline": pipe, "rep": rep})
            out["runs"].append(r)
    print("SWEEP " + json.dumps(out), flush=True)


def cmd_metrics(a):
    x = load_x(a.data)
    emb = np.load(a.emb).astype(np.float32)
    knn = np.load(a.knn)["indices"] if a.knn else None
    q = sample_queries(x.shape[0], a.sample)
    print(json.dumps(embedding_metrics(x, emb, q, knn_idx=knn)))


def cmd_compare(a):
    """Metrics of many embeddings (one data load): one JSON line per file."""
    x = load_x(a.data)
    q = sample_queries(x.shape[0], a.sample)
    for path in a.emb:
        emb = np.load(path).astype(np.float32)
        t0 = time.perf_counter()
        r = embedding_metrics(x, emb, q)
        r.update({"file": os.path.basename(path), "seconds": round(time.perf_counter() - t0, 2),
                  "finite": bool(np.isfinite(emb).all())})
        print(json.dumps(r), flush=True)


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    m = sub.add_parser("main")
    m.add_argument("--data", required=True)
    m.add_argument("--name", required=True)
    m.add_argument("--out", required=True)
    m.add_argument("--spread", type=int, default=5)
    m.add_argument("--metrics-sample", type=int, default=5000)
    m.add_argument("--seeded-compat", action="store_true")
    s = sub.add_parser("sweep")
    s.add_argument("--data", required=True)
    s.add_argument("--name", required=True)
    s.add_argument("--reps", type=int, default=1)
    e = sub.add_parser("metrics")
    e.add_argument("--data", required=True)
    e.add_argument("--emb", required=True)
    e.add_argument("--knn")
    e.add_argument("--sample", type=int, default=5000)
    c = sub.add_parser("compare")
    c.add_argument("--data", required=True)
    c.add_argument("--sample", type=int, default=5000)
    c.add_argument("emb", nargs="+")
    a = p.parse_args()
    {"main": cmd_main, "sweep": cmd_sweep, "metrics": cmd_metrics, "compare": cmd_compare}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main())
