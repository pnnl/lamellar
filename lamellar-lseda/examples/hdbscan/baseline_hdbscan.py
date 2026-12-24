#!/usr/bin/env python3
"""HDBSCAN reference for lamellar-lseda: fast_hdbscan 0.3.4 (examples/requirements.txt) on a *shared* kNN graph.

Subcommands
-----------
ref      --knn K.npz --out DIR --name NAME [--min-samples 10] [--min-cluster-size 10] [--reps 3] [--k-trunc K]
         [--bridge inf|exact --data X.npy]
         fast_hdbscan's kNN-graph path (``compute_mst_from_knn_graph`` without the pynndescent build): core distance
         ``dists[:, min_samples - 1]`` (self in column 0), MRD edge list from the kNN rows, Kruskal, ``+inf`` bridges
         for a forest, then ``clusters_from_spanning_tree`` (EOM, allow_single_cluster=False). Writes
         ``NAME-ref-mst.npy``, ``NAME-ref-labels.npy``, ``NAME-ref-prob.npy`` (membership strengths) and
         ``NAME-ref.json`` (per-stage seconds, warm and cold). ``--k-trunc K`` uses the first K kNN columns.
         ``--bridge exact`` replaces the ``+inf`` bridges of a forest by the exact lightest mutual-reachability edges
         between the trees (numpy brute force from the points outside the largest tree, then Kruskal on the trees),
         an independent reference for lamellar-lseda's ``bridge_exact``.
compare  --ref-dir DIR --name NAME --ours-mst M.npy --ours-labels L.npy [--ours-prob P.npy] [--min-cluster-size 10]
         [--out J.json]
         MST weight (finite weights summed in increasing order, f64), edge sets, ARI / AMI of our labels against the
         reference's, fast_hdbscan's extraction run on *our* MST (which must give our labels exactly), and with
         ``--ours-prob`` the membership strengths against both (bitwise f32 and max abs difference).
gen      --out DIR --name NAME --n N [--d 4] [--clusters 20] [--sep 6.0] [--k 15] [--seed 20261223] [--jobs 64]
         [--algo sklearn|ckdtree]
         A Gaussian mixture (numpy PCG64 from the seed: labels uniform, centres N(0, sep^2 I), unit noise), f32, and
         its exact euclidean kNN (scikit-learn KD-tree, or scipy's cKDTree with ``--algo ckdtree``; self in column
         0): ``NAME-X.npy``, ``NAME-y.npy`` and ``NAME-knn.npz`` (``indices`` int32, ``dists`` f32, stored members),
         plus ``NAME-gen.json``.

The script only calls the released package; the Rust code implements the algorithm from its description.
"""
import argparse
import json
import os
import sys
import time

import numpy as np


def load_knn(path):
    z = np.load(path)
    return z["indices"].astype(np.int32), z["dists"].astype(np.float64)


def forest_weight(w):
    w = np.sort(np.asarray(w, dtype=np.float64))
    return float(np.sum(w[np.isfinite(w)]))


def exact_bridges(X, core, comp, chunk=512):
    labs, comp_i, cnt = np.unique(comp, return_inverse=True, return_counts=True)
    c = labs.shape[0]
    big = int(np.argmax(cnt))
    X64 = X.astype(np.float64)
    sq = (X64 * X64).sum(1)
    core32 = core.astype(np.float32)
    cols = [np.where(comp_i == b)[0] for b in range(c)]
    best = {}
    for A in range(c):
        if A == big:
            continue
        srcA = cols[A]
        for s0 in range(0, srcA.shape[0], chunk):
            rows = srcA[s0:s0 + chunk]
            d2 = sq[rows, None] + sq[None, :] - 2.0 * (X64[rows] @ X64.T)
            d = np.sqrt(np.maximum(d2, 0.0)).astype(np.float32)
            w = np.maximum(np.maximum(d, core32[rows, None]), core32[None, :])
            for b in range(c):
                if b == A:
                    continue
                sub = w[:, cols[b]]
                k = int(np.argmin(sub))
                i, jl = divmod(k, sub.shape[1])
                wv = sub[i, jl]
                if not np.isfinite(wv):
                    continue
                a = int(rows[i]); j = int(cols[b][jl])
                key = (min(A, b), max(A, b))
                cand = (float(wv), min(a, j), max(a, j))
                if key not in best or cand < best[key]:
                    best[key] = cand
    order = sorted(best.items(), key=lambda kv: kv[1])
    parent = list(range(c))

    def find(x):
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x

    out = []
    for (A, b), (wv, a, j) in order:
        ra, rb = find(A), find(b)
        if ra != rb:
            parent[ra] = rb
            out.append((a, j, wv))
    return np.asarray(out, dtype=np.float64).reshape(-1, 3), c, int(cnt.sum() - cnt[big])


def ref_once(ind, dist, ms, mcs, X=None):
    import fast_hdbscan
    from fast_hdbscan.hdbscan import clusters_from_spanning_tree
    from fast_hdbscan.kruskal import _resolve_cl_params
    from fast_hdbscan.nndescent import _kruskal_mst_from_knn
    from fast_hdbscan.precomputed import bridge_forest_with_inf

    n = ind.shape[0]
    t = {}
    t0 = time.perf_counter()
    if ms <= 1:
        core = np.zeros(n)
    elif ms <= ind.shape[1]:
        core = dist[:, ms - 1].copy()
    else:
        core = np.full(n, np.inf)
    cl = _resolve_cl_params(n)
    mst, ncomp, comp = _kruskal_mst_from_knn(ind, dist, core, n, cl)
    t["mst"] = time.perf_counter() - t0
    finite_edges = mst.shape[0]
    binfo = None
    if ncomp > 1:
        if X is not None:
            tb = time.perf_counter()
            br, ntrees, nsrc = exact_bridges(X, core, comp)
            t["bridge_exact"] = time.perf_counter() - tb
            binfo = {"trees": ntrees, "sources": nsrc, "edges": int(br.shape[0])}
            mst = np.vstack([mst, br])
        else:
            mst = bridge_forest_with_inf(mst, comp, n)
    t1 = time.perf_counter()
    labels, prob, _, _, _ = clusters_from_spanning_tree(mst, min_cluster_size=mcs)
    t["extract"] = time.perf_counter() - t1
    ver = fast_hdbscan.__version__ if hasattr(fast_hdbscan, "__version__") else "0.3.4"
    return mst, labels, prob, ncomp, finite_edges, t, ver, binfo


def cmd_ref(a):
    import numba

    ind, dist = load_knn(a.knn)
    if a.k_trunc:
        ind, dist = np.ascontiguousarray(ind[:, :a.k_trunc]), np.ascontiguousarray(dist[:, :a.k_trunc])
    X = None
    if a.bridge == "exact":
        X = np.load(a.data, mmap_mode="r")
        X = np.asarray(X, dtype=np.float32).reshape(X.shape[0], -1)
        # the kNN distances must be euclidean distances of these rows
        rs = np.random.default_rng(0).choice(X.shape[0], 64, replace=False)
        chk = np.linalg.norm(X[rs].astype(np.float64) - X[ind[rs, 1]].astype(np.float64), axis=1)
        rel = float(np.max(np.abs(chk - dist[rs, 1]) / np.maximum(dist[rs, 1], 1e-30)))
        print(f"REF metric check: max rel diff of kNN column 1 against euclidean = {rel:.3e}", flush=True)
        if rel > 1e-4:
            raise SystemExit("kNN distances are not euclidean distances of --data")
    reps = []
    for r in range(a.reps):
        mst, labels, prob, ncomp, fe, t, ver, binfo = ref_once(ind, dist, a.min_samples, a.min_cluster_size, X)
        reps.append(t)
        print(f"REF rep={r} mst={t['mst']:.3f}s extract={t['extract']:.3f}s", flush=True)
    os.makedirs(a.out, exist_ok=True)
    np.save(os.path.join(a.out, f"{a.name}-ref-mst.npy"), mst)
    np.save(os.path.join(a.out, f"{a.name}-ref-labels.npy"), labels.astype(np.int64))
    np.save(os.path.join(a.out, f"{a.name}-ref-prob.npy"), np.asarray(prob, dtype=np.float32))
    k = int(labels.max()) + 1 if labels.size else 0
    rec = {
        "name": a.name, "knn": a.knn, "n": int(ind.shape[0]), "k": int(ind.shape[1]),
        "min_samples": a.min_samples, "min_cluster_size": a.min_cluster_size,
        "fast_hdbscan": ver, "numba_threads": numba.get_num_threads(),
        "threading_layer": os.environ.get("NUMBA_THREADING_LAYER", ""),
        "components": int(ncomp), "finite_edges": int(fe), "bridge": a.bridge, "bridge_exact": binfo,
        "k_trunc": a.k_trunc,
        "mst_weight": forest_weight(mst[:, 2]), "clusters": k, "noise": int((labels < 0).sum()),
        "reps": reps, "cold_rep0_includes_jit": True,
    }
    with open(os.path.join(a.out, f"{a.name}-ref.json"), "w") as f:
        json.dump(rec, f, indent=1)
    print("REFREC " + json.dumps({x: rec[x] for x in ("name", "components", "mst_weight", "clusters", "noise")}))


def cmd_compare(a):
    from fast_hdbscan.hdbscan import clusters_from_spanning_tree
    from sklearn.metrics import adjusted_mutual_info_score, adjusted_rand_score

    ref_mst = np.load(os.path.join(a.ref_dir, f"{a.name}-ref-mst.npy"))
    ref_lab = np.load(os.path.join(a.ref_dir, f"{a.name}-ref-labels.npy"))
    mst = np.load(a.ours_mst)
    lab = np.load(a.ours_labels)
    n = lab.shape[0]

    def edge_set(m):
        # edges as sorted int64 codes min * n + max (numpy, so that 1e8 edges fit)
        m = m[np.isfinite(m[:, 2])]
        a_ = np.minimum(m[:, 0], m[:, 1]).astype(np.int64)
        b_ = np.maximum(m[:, 0], m[:, 1]).astype(np.int64)
        return np.unique(a_ * n + b_), m

    es_o, mo = edge_set(mst)
    es_r, mr = edge_set(ref_mst)
    common = int(np.intersect1d(es_o, es_r, assume_unique=True).shape[0])
    w_o, w_r = forest_weight(mo[:, 2]), forest_weight(mr[:, 2])
    so, sr = np.sort(mo[:, 2]), np.sort(mr[:, 2])
    same_seq = so.shape == sr.shape and bool(np.all(so.astype(np.float32) == sr.astype(np.float32)))
    # fast_hdbscan's extraction on our MST (bridged the same way)
    from fast_hdbscan.precomputed import bridge_forest_with_inf
    from scipy.sparse import coo_matrix
    from scipy.sparse.csgraph import connected_components

    fin = mst[np.isfinite(mst[:, 2])]
    g = coo_matrix((np.ones(fin.shape[0]), (fin[:, 0].astype(np.int64), fin[:, 1].astype(np.int64))), shape=(n, n))
    ncomp, comp = connected_components(g, directed=False)
    bridged = bridge_forest_with_inf(fin, comp, n) if ncomp > 1 else fin
    lab_x, prob_x, _, _, _ = clusters_from_spanning_tree(bridged, min_cluster_size=a.min_cluster_size)

    def same_partition(x, y):
        # identical up to renaming of the cluster ids, noise (-1) fixed: the (x, y) label pairs form a bijection
        if not np.array_equal(x < 0, y < 0):
            return False
        k = x >= 0
        pairs = np.unique(np.stack([x[k].astype(np.int64), y[k].astype(np.int64)]), axis=1)
        return np.unique(pairs[0]).shape[0] == pairs.shape[1] == np.unique(pairs[1]).shape[0]

    out = {
        "name": a.name, "n": int(n), "components_ours": int(ncomp),
        "mst_weight_ours": w_o, "mst_weight_ref": w_r, "mst_weight_rel_diff": abs(w_o - w_r) / max(abs(w_r), 1e-300),
        "mst_sorted_weights_equal_f32": same_seq,
        "finite_edges_ours": int(mo.shape[0]), "finite_edges_ref": int(mr.shape[0]),
        "edges_common": common, "edges_only_ours": int(es_o.shape[0]) - common,
        "clusters_ours": int(lab.max()) + 1, "clusters_ref": int(ref_lab.max()) + 1,
        "noise_ours": int((lab < 0).sum()), "noise_ref": int((ref_lab < 0).sum()),
        "ari_vs_ref": float(adjusted_rand_score(ref_lab, lab)),
        "ami_vs_ref": float(adjusted_mutual_info_score(ref_lab, lab)),
        "ari_vs_ref_extraction_on_our_mst": float(adjusted_rand_score(lab_x, lab)),
        "identical_to_ref_extraction_on_our_mst": same_partition(lab, lab_x),
        "identical_to_ref": same_partition(lab, ref_lab),
    }
    if a.ours_prob:
        po = np.load(a.ours_prob).astype(np.float32)
        pr = np.load(os.path.join(a.ref_dir, f"{a.name}-ref-prob.npy")).astype(np.float32)
        px = np.asarray(prob_x, dtype=np.float32)
        out["prob_equal_ref_f32"] = int(np.sum(po == pr))
        out["prob_max_abs_diff_ref"] = float(np.max(np.abs(po.astype(np.float64) - pr)))
        out["prob_equal_extraction_on_our_mst_f32"] = int(np.sum(po == px))
        out["prob_max_abs_diff_extraction_on_our_mst"] = float(np.max(np.abs(po.astype(np.float64) - px)))
    print("COMPARE " + json.dumps(out))
    if a.out:
        with open(a.out, "a") as f:
            f.write(json.dumps(out) + "\n")


def cmd_gen(a):
    from sklearn.neighbors import NearestNeighbors

    t0 = time.perf_counter()
    rng = np.random.Generator(np.random.PCG64(a.seed))
    y = rng.integers(0, a.clusters, size=a.n, dtype=np.int64)
    centres = a.sep * rng.standard_normal((a.clusters, a.d))
    X = (centres[y] + rng.standard_normal((a.n, a.d))).astype(np.float32)
    t_gen = time.perf_counter() - t0
    t1 = time.perf_counter()
    if a.algo == "ckdtree":
        from scipy.spatial import cKDTree

        tree = cKDTree(X)
        ind = np.empty((a.n, a.k), dtype=np.int32)
        dist = np.empty((a.n, a.k), dtype=np.float32)
        step = 5_000_000
        for s0 in range(0, a.n, step):
            d_, i_ = tree.query(X[s0:s0 + step], k=a.k, workers=a.jobs)
            ind[s0:s0 + step] = i_
            dist[s0:s0 + step] = d_
            print(f"GEN knn rows {s0 + d_.shape[0]} of {a.n} at {time.perf_counter() - t1:.0f}s", flush=True)
        del tree
    else:
        nn = NearestNeighbors(n_neighbors=a.k, algorithm="kd_tree", n_jobs=a.jobs).fit(X)
        dist, ind = nn.kneighbors(X)
    t_knn = time.perf_counter() - t1
    ind = ind.astype(np.int32)
    dist = dist.astype(np.float32)
    # self in column 0 (duplicates can put another point there)
    me = np.arange(a.n, dtype=np.int32)
    bad = np.where(ind[:, 0] != me)[0]
    for i in bad:
        row = ind[i]
        p = np.where(row == i)[0]
        if p.size:
            row[[0, p[0]]] = row[[p[0], 0]]
            dist[i, [0, p[0]]] = dist[i, [p[0], 0]]
        else:
            row[1:] = row[:-1].copy()
            dist[i, 1:] = dist[i, :-1].copy()
            row[0] = i
            dist[i, 0] = 0.0
    os.makedirs(a.out, exist_ok=True)
    np.save(os.path.join(a.out, f"{a.name}-X.npy"), X)
    np.save(os.path.join(a.out, f"{a.name}-y.npy"), y)
    np.savez(os.path.join(a.out, f"{a.name}-knn.npz"), indices=ind, dists=dist)
    rec = {"name": a.name, "n": a.n, "d": a.d, "clusters": a.clusters, "sep": a.sep, "k": a.k, "seed": a.seed,
           "rng": "numpy PCG64", "numpy": np.__version__, "knn": ("scipy cKDTree (exact)" if a.algo == "ckdtree" else "sklearn NearestNeighbors kd_tree (exact)"),
           "self_fixed_rows": int(bad.size), "seconds_gen": t_gen, "seconds_knn": t_knn, "jobs": a.jobs}
    with open(os.path.join(a.out, f"{a.name}-gen.json"), "w") as f:
        json.dump(rec, f, indent=1)
    print("GEN " + json.dumps(rec), flush=True)


def main():
    p = argparse.ArgumentParser()
    s = p.add_subparsers(dest="cmd", required=True)
    r = s.add_parser("ref")
    r.add_argument("--knn", required=True)
    r.add_argument("--out", required=True)
    r.add_argument("--name", required=True)
    r.add_argument("--min-samples", type=int, default=10)
    r.add_argument("--min-cluster-size", type=int, default=10)
    r.add_argument("--reps", type=int, default=3)
    r.add_argument("--k-trunc", type=int, default=0)
    r.add_argument("--bridge", choices=["inf", "exact"], default="inf")
    r.add_argument("--data", default="")
    c = s.add_parser("compare")
    c.add_argument("--ref-dir", required=True)
    c.add_argument("--name", required=True)
    c.add_argument("--ours-mst", required=True)
    c.add_argument("--ours-labels", required=True)
    c.add_argument("--min-cluster-size", type=int, default=10)
    c.add_argument("--ours-prob", default="")
    c.add_argument("--out", default="")
    g = s.add_parser("gen")
    g.add_argument("--out", required=True)
    g.add_argument("--name", required=True)
    g.add_argument("--n", type=int, required=True)
    g.add_argument("--d", type=int, default=4)
    g.add_argument("--clusters", type=int, default=20)
    g.add_argument("--sep", type=float, default=6.0)
    g.add_argument("--k", type=int, default=15)
    g.add_argument("--seed", type=int, default=20261223)
    g.add_argument("--jobs", type=int, default=64)
    g.add_argument("--algo", choices=["sklearn", "ckdtree"], default="sklearn")
    a = p.parse_args()
    {"ref": cmd_ref, "compare": cmd_compare, "gen": cmd_gen}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main())
