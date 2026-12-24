# Changelog

## 0.1.0 (2026-12-24, with Lamellar 0.9.2 "Stability and Performance")

**Experimental.** First version of lamellar-lseda (large-scale exploratory data analysis on Lamellar). The interfaces
may change in any release.

- **Data:** loaders for `.npy`, `.npz` members and IDX (MNIST) files, writers, synthetic generators seeded from global
  ids, a seeded bijective row permutation applied before partitioning, and a run record (JSON: stage timers, peak RSS,
  digests) written by every run.
- **UMAP** from a kNN graph computed elsewhere (umap-learn's, through `--knn-from`) or by the serial brute-force kNN:
  the distributed CSR transpose, bandwidths and memberships (umap-learn's bisection), the fuzzy union merged in place,
  and the compat-style SGD layout distributed by rows, in these modes:
  - `e2`: on-demand reads of remote positions (one aggregated active message per destination PE), the primary mode;
  - `e1`: a per-round replica of the whole embedding, a small-scale reference that agrees with `e2` bit for bit;
  - `e2h` and `e2he`: the `e2` reads through lamellar-solvers' `Published` halo, row-granular and element-granular;
  - `gs`: the reference's edge-ordered sweep per PE (Gauss-Seidel within a PE), bitwise reproducible at a fixed PE
    count;
  - `e3`: uncoordinated updates on a live table, nondeterministic;
  - `ref` (runner only): the serial edge-ordered reference sweep on one PE, for diagnosis.

  The deterministic modes give the same bits for any number of threads at a fixed PE count.
- **HDBSCAN** from a kNN graph: core distances, the mutual-reachability graph, the minimum spanning forest by
  distributed Borůvka, and the serial extraction (condensed tree, EOM selection, labels, membership strengths) on
  PE 0, with output compatible with fast_hdbscan's kNN-graph path. Options:
  - ties: `ref` (default) orders equal weights as fast_hdbscan's Kruskal pass does; `minmax` orders them by the
    stored ids (cheaper);
  - bridging of a disconnected kNN graph: `inf` (default) joins the trees with `+inf` edges, as fast_hdbscan does;
    `exact` joins them by their exact lightest mutual-reachability edges over all pairs of points.
- **Union-find:** a disjoint-set forest with an optional per-set payload combined on merge (`SetPayload`, a
  prototype, not a settled interface), and distributed pointer jumping for the Borůvka hooking step.
- **Metrics:** kNN recall, trustworthiness, continuity and kNN preservation on a sample of query points.
- **Harness:** `lamellar-lseda-dist-tests`: the distributed tests with bitwise digests (launched on 1-4 PEs by
  `cargo test`), and the `lseda-umap` and `lseda-hdbscan` runners.
- **Python baselines** (not part of the checks): umap-learn and fast_hdbscan reference runs and comparisons under
  `examples/umap` and `examples/hdbscan`, the dataset download script `examples/data/fetch_data.py`, and the pinned
  versions in `examples/requirements.txt`.
- **Release checks:** `ci/local-checks.sh` and `deny.toml`, as for lamellar-solvers and lamellar-pde.
