# lamellar-lseda: large-scale exploratory data analysis on Lamellar

**Experimental.** Published on crates.io as 0.1 with Lamellar 0.9.2. Its API is not stable yet and may change in
0.2.

```toml
[dependencies]
lamellar-lseda = { version = "0.1", features = ["lamellar"] }
lamellar = { version = "0.9.2", features = ["enable-ucx"] }
```

The application picks Lamellar's backend and launcher features; without `lamellar` the crate builds its local
kernels only.

lamellar-lseda computes a UMAP layout and an HDBSCAN clustering from a k-nearest-neighbour (kNN) graph. The rows of
the graph are distributed over the processing elements (PEs) of a [Lamellar](https://github.com/pnnl/lamellar) team.
The communication goes through the `Comm` collectives and the `Halo` row fetches of
[lamellar-solvers](../lamellar-solvers). The kNN graph is an input: it is computed elsewhere (for example by
umap-learn or an exact KD-tree search) and read from an `.npz` file. Each PE reads only its own rows.

("EDA" means exploratory data analysis, not electronic design automation.)

## Contents

- [Methods](#methods)
- [Determinism and validation](#determinism-and-validation)
- [Initial performance](#initial-performance)
- [How to](#how-to)
- [Checks](#checks)
- [Limitations and next steps](#limitations-and-next-steps)
- [References](#references)
- [Licence](#licence)

## Methods

### Data layout

- **Input.** A kNN graph of `n` points is stored as two `.npz` members: `indices` (n × k, int32 or int64,
  original ids, the point itself in column 0) and `dists` (n × k, f32). The `.npz` must be stored uncompressed
  (`numpy.savez`); compressed members are refused.
- **Permutation.** Before partitioning, row ids go through a seeded bijection of `0..n` (`data::Perm`). It is a
  4-round Feistel network with cycle walking, computed per id in O(1) memory. An input ordered by class or by time is
  therefore spread over the PEs. `--permute none` keeps the input order.
- **Partition.** The permuted ids are split into equal contiguous blocks, one per PE (`Partition::equal`). Each PE
  reads its rows straight from the file at their offsets.
- **Communication.** All communication is aggregated per destination: one active message per destination PE and
  batch. No per-element remote operation is issued.
  - The distributed CSR transpose (`graph::transpose`) sends every entry to the owner of its column, then
    counting-sorts by row and sorts each row by source id. Its result does not depend on message arrival order.
  - Remote rows are read through lamellar-solvers' `Published::fetch_rows`: one message per owner, one offset per row.
  - The f32 minimum and maximum all-reduces (`Comm::allreduce_min_f32`, `allreduce_max_f32`) and the variable-length
    all-gather (`Comm::allgatherv_u64`) are exact, give the same bits on every PE and do not depend on the reduction
    tree.

### UMAP

The pipeline follows umap-learn 0.6.1's compatibility pipeline (the published UMAP algorithm [1]), starting from a
given kNN graph.

1. **Bandwidths and memberships.** For each row, `rho_i` is the distance to the nearest neighbour, and `sigma_i` is
   found by bisection so that `sum_j exp(-(d_ij - rho_i) / sigma_i) = log2 k`. The constants, iteration count and
   per-quantity precision are umap-learn's: f32 where umap-learn uses f32. Rows are independent. The only global
   value is the mean finite kNN distance, which sets the `sigma` floor and is computed with one f64 all-reduce.
2. **Fuzzy union.** `A + Aᵀ − A ∘ Aᵀ` is computed with the distributed transpose and merged into `A`'s own storage
   (rows merged backwards, then compacted), so no third matrix is built. The arithmetic is f32, as in scipy's sparse
   arithmetic.
3. **Layout setup.** This step fits `a, b` of `1 / (1 + a x^(2b))` (Levenberg–Marquardt on umap-learn's target
   curve), unless `--ab` is given. It also prunes weights below `w_max / n_epochs` and builds umap-learn's per-edge
   sampling schedules.
4. **Initialization.** Either uniform in `[-10, 10]` from `(seed, original id)` (`--init random`), or the rows of
   a given `.npy`. Both are then rescaled to `[0, 10]`. Spectral initialization is not implemented.
5. **SGD layout.** Each epoch uses umap-learn's compatibility kernel:
   - attraction `-2ab d^(2(b-1)) / (1 + a d^(2b))` along each edge;
   - repulsion `2γb / ((0.001 + d²)(1 + a d^(2b)))` from uniform negative samples;
   - each gradient coordinate clipped to `[-4, 4]`;
   - umap-learn's learning-rate decay.

   Negative sample `p` of edge slot `s` of vertex `i` in epoch `e` is a SplitMix64 hash of `(seed, e, i, s, p)`, so
   it depends only on global ids and the seed.

Layout modes (`--mode`):

| Mode | How remote positions are read and written | Determinism |
|---|---|---|
| `e2` (default) | Vertex-centric. Each round, every PE publishes a snapshot of its positions. The ids it needs (neighbours of firing edges and negatives: sorted, unique, remote) are fetched with one message per owner. Each vertex is updated from the snapshot and its own row. Under `move_other` the two attractions of an edge become a doubled attraction on each endpoint. | Bitwise across thread counts. With 1 round per epoch, also across PE counts, backends and node counts. |
| `e2h` | `e2`, with the fetch done by lamellar-solvers' row-granular `Published::fetch_rows` | Same bits as `e2` |
| `e2he` | `e2`, with the element-granular `Published::fetch_ids` (one index per f32). Kept to measure the difference. | Same bits as `e2` |
| `e1` | `e2` semantics, but every PE fetches the whole embedding each round (`Halo`). A small-scale reference. | Same bits as `e2` |
| `gs` | Gauss–Seidel edge sweep per PE, in umap-learn's edge order. A firing edge moves both endpoints at once. A remote endpoint moves in a local cache; at the end of each round its summed move goes to the owner, which applies the moves sorted by (row, source PE). | Bitwise at a fixed PE count. Depends on the PE count. |
| `e3` | The `gs` sweep on live remote values: reads are messages on current values, adds are fire-and-forget compare-and-swap messages, with one barrier per epoch | **Not deterministic** |
| `ref` | Serial edge-ordered sweep of the compatibility kernel. A diagnostic; needs 1 PE and `--permute none`. | Bitwise |

`--rounds R` sets the number of snapshots (`e1`, `e2*`) or exchanges (`gs`) per epoch. On one PE, `gs` is exactly
`ref`.

### HDBSCAN

The method is HDBSCAN [2, 3], computed on the kNN graph as fast_hdbscan 0.3.4's kNN-graph path does.

- **Core distances.** `core_i` is the distance to neighbour `min_samples − 1`, counting the point itself in column 0.
  The input needs `k ≥ min_samples`.
- **Mutual reachability.** Each edge of the union of the kNN graph and its transpose gets the weight
  `max(core_i, core_j, d_ij)`. This uses the transpose, a min-merge, and one row-granular fetch of the remote core
  distances.
- **Minimum spanning forest by distributed Borůvka [4].** Each vertex carries its component's root id. One round:
  1. fetch the component labels of remote neighbours;
  2. drop internal edges in place, and find each row's lightest outgoing edge;
  3. send the lightest edge per component to the owner of its root;
  4. hook roots along the chosen edges (on a mutual choice the smaller id stays root);
  5. pointer-jump to the new roots and relabel.

  The rounds stop when no component has an outgoing edge. A disconnected graph gives a spanning forest with one tree
  per component.
- **Ties.** Edges are compared in a strict total order, so the forest is unique.
  - `--ties ref` (the default): `(w, key)` with `key = original_row × k + slot` of the edge's first directed kNN
    entry, held as a u64. This is the order of fast_hdbscan's stable Kruskal pass, so equal weights resolve to the
    same forest. Forest edges are oriented from that entry's row.
  - `--ties minmax`: `(w, min id, max id)` on the stored (permuted) ids. It is cheaper (no key transpose), but the
    forest can depend on the permutation when weights tie.
- **Forest bridging.**
  - `--bridge inf` (the default) joins consecutive trees by `+∞` edges between their smallest ids, as fast_hdbscan
    does. Points joined only at `λ = 0` become noise.
  - `--bridge exact --data X.npy` finds the exact lightest mutual-reachability edge between trees over all pairs of
    points, by Borůvka over the trees. In each round the points outside the largest tree are all-gathered, every PE
    brute-forces its own points against them, and two u64 all-reduces pick each source's lightest edge in the order
    `(w, min, max)`. Distances are accumulated in f64 and rounded to f32. A round that would gather more than
    `--bridge-max` values (sources × d, default 2²⁴) is refused with an error.
- **Extraction.** The forest is gathered to PE 0 and extracted there, serially, following Campello et al. [2]:
  - single-linkage tree from the edges sorted by `(w, a, b)`;
  - condensed tree with `min_cluster_size` and `λ = 1/w`;
  - excess-of-mass (EOM) selection without the root (`allow_single_cluster = false`). The selection is non-recursive:
    one pass in decreasing cluster id order, then one in increasing order;
  - labels from the nearest selected ancestor, `-1` for noise.
- **Membership strengths.** These follow fast_hdbscan's `probabilities_`: `min(λ_p, λ_max) / λ_max` for a labelled
  point, where `λ_max` is the largest point λ directly under the selected cluster. The value is 0 for noise. They are
  computed in f64 and stored as f32.
- **Union-find payload (prototype).** The serial `DisjointSet` takes an optional per-set payload (`SetPayload`) that
  is merged on union. It is a prototype, not a settled interface, and the distributed pointer jumping does not
  carry it.

## Determinism and validation

What is bitwise reproducible:

- **UMAP `e1`, `e2`, `e2h`, `e2he`** are bitwise identical across thread counts at any PE count, and bitwise
  identical to each other.
  - With `--rounds 1`, the MNIST embedding had one digest at 1, 2, 4, 8, 16, 32 and 64 PEs, for every thread split
    tried, and on 2 nodes on both UCX and libfabric.
  - The negatives are keyed on permuted ids, so `--permute none` gives a different, equally reproducible layout.
- **UMAP `gs`** is bitwise at a fixed PE count.
- **UMAP `e3`** is not reproducible, and its run record says so.
- **HDBSCAN with `--ties ref`**: the forest, labels and membership strengths are bitwise identical across PE counts,
  thread counts, permutations, backends (UCX, libfabric) and node counts. Measured from 1 PE to 32 nodes.
- **HDBSCAN with `--ties minmax`**: the same holds for a fixed permutation.

Every run writes a JSON record, described under [Outputs](#outputs). It states the determinism tier of the run.

### Comparison with umap-learn 0.6.1 (MNIST, Fashion-MNIST; 70,000 × 784; k = 15; umap-learn's own kNN)

- **Fuzzy graph.**
  - `rho`: 70,000/70,000 bitwise equal on both datasets.
  - Graph sparsity pattern: identical (nnz 1,451,248 for MNIST and 1,590,208 for Fashion-MNIST).
  - `sigma`: 69,031/70,000 (MNIST) and 69,006/70,000 (Fashion-MNIST) bitwise equal. The maximum relative
    difference is 1.21e-5 for MNIST.
  - Every `sigma` of ours meets the bisection tolerance in f32. On MNIST, umap-learn's does on 69,534 rows.
  - Maximum absolute weight difference: 2.8e-6 (MNIST) and 3.1e-6 (Fashion-MNIST).

  The remaining differences come from umap-learn's `fastmath` reassociation of f32 sums.
- **Layout quality.** The table gives trustworthiness T15, continuity C15 and kNN preservation P15, on 5,000 query
  points with exact ranks. MNIST, 200 epochs.

| Run | T15 | C15 | P15 |
|---|---|---|---|
| umap-learn compat, spectral init (given), 5 runs | 0.9512–0.9531 | 0.9795–0.9803 | 0.1181–0.1226 |
| `gs --rounds 4`, same init, 64 PEs, 2 seeds | 0.9516–0.9523 | 0.9798 | 0.1150–0.1184 |
| `e2`, same init, 5 seeds | 0.9445–0.9506 | 0.9800–0.9803 | 0.1179–0.1225 |
| umap-learn compat, random init, 5 runs | 0.9507–0.9532 | 0.9704–0.9775 | 0.1202–0.1252 |
| `gs --rounds 4`, random init, 64 PEs, 2 seeds | 0.9521–0.9529 | 0.9757–0.9779 | 0.1168–0.1207 |

With 4 or more rounds per epoch, `gs` is inside umap-learn's run-to-run spread for T15 and C15. Its median Procrustes
displacement from umap-learn's layouts (given init) is 0.030–0.045 RMS radii against five of umap-learn's six runs
and 0.076–0.102 against the sixth, an outlier; between umap-learn's own runs it is 0.015–0.073.
The vertex-centric `e2` is 2–3× further away (0.146–0.196). This is a property of the formulation, not of the
gradient kernel: the serial `ref` port reproduces umap-learn's metrics and displacement. For layouts meant to match
umap-learn, use `--mode gs --rounds 4`.

### Comparison with fast_hdbscan 0.3.4 (min_samples = min_cluster_size = 10, shared kNN, `--ties ref`)

| Data | k | PE counts checked | MST edges in common | Labels | Membership strengths |
|---|---|---|---|---|---|
| MNIST | 15 | 1, 4, 16, 64; 32 and 128 on 2 nodes | 69,999/69,999 | identical (18 clusters) | 70,000/70,000 bitwise |
| Fashion-MNIST | 15 | same | 69,999/69,999 | identical (4 clusters) | 70,000/70,000 bitwise |
| Gaussian mixture, 1e5 points, 15 kNN trees, `--bridge inf` | 15 | 1, 16, 64 | 99,985/99,985 | identical (18) | bitwise |
| same, `--bridge exact`, against an independent numpy reference | 15 | 1, 16, 64 | 99,999/99,999 | identical (18) | bitwise |
| Gaussian mixture, 1e7 points (see below) | 15 | 16 | 9,999,999/9,999,999 | identical (2 clusters, 313,864 noise) | 1e7/1e7 bitwise |
| Gaussian mixture, 1e8 points (see below) | 15 | 256 (16 nodes) | 99,999,999/99,999,999 | identical (4 clusters, 779,831 noise) | 1e8/1e8 bitwise |

The MST weights are equal, with a relative difference of 0; for MNIST the weight is 88280158.88555908.

With `--ties minmax`, MNIST gives ARI 0.999186 against fast_hdbscan (19 clusters against 18). Ties in the
mutual-reachability weights make the MST non-unique, and only `--ties ref` reproduces fast_hdbscan's choice.

At 1e8 points the digests are also identical at 2, 4, 8, 16 and 32 nodes on both backends. At this size the
comparison checks the MST edge sets and weights, the labels and the membership strengths array by array against
fast_hdbscan's; it does not rerun fast_hdbscan's extraction on the lseda MST, which takes about an hour there.

## Initial performance

These are initial measurements on a Lamellar 0.9.x pre-release, with all timings of a table taken on the same
Lamellar commit. The kNN graph is read from a file and its construction is not included.

**Conditions.**

- **Nodes.** An InfiniBand cluster of nodes with two 32-core AMD EPYC 7502 processors (64 cores, 8 NUMA
  domains), 256 GB of memory and one 100 Gb/s InfiniBand (HDR100) port.
- **PE shape.** 16 PEs per node. Each PE has 4 cores: `LAMELLAR_THREADS=1` plus a rayon pool of 4 threads
  (`LSEDA_THREADS=4`), launched with `srun --cpu-bind=cores`.
- **Backends.** UCX, and libfabric where shown.
- **Lamellar heap.** Static (`LAMELLAR_HEAP_MODE=static`): 256 MB for MNIST, 1 GB at 1e7 points, 4 GB at 1e8 points.
- **Synthetic data.** Gaussian mixtures from `baseline_hdbscan.py gen` with the default seed:
  - d = 4, 20 clusters with centres from N(0, 2² I) (`--sep 2`), unit noise;
  - exact euclidean kNN, k = 15;
  - rows in random cluster order, run with `--permute none`;
  - HDBSCAN settings: min_samples = min_cluster_size = 10, `--ties ref`.

### HDBSCAN: Borůvka wall time (seconds, best of repetitions)

| Nodes (PEs) | 1e7 UCX | 1e7 libfabric | 1e8 UCX | 1e8 libfabric |
|---|---|---|---|---|
| 1 (16) | 3.67 | — | — | — |
| 2 (32) | 1.98 | 1.97 | 31.7 | 31.5 |
| 4 (64) | 1.09 | 1.07 | 13.4 | 13.2 |
| 8 (128) | 0.68 | 0.66 | 6.83 | 6.64 |
| 16 (256) | 0.56 | 0.56 | 3.89 | 3.80 |
| 32 (512) | 0.66 | 0.67 | 2.31 | 2.22 |

- **Rounds.** At 1e7 points Borůvka takes 8 rounds (30 pointer-jump rounds). At 1e8 it takes 9 rounds (37
  pointer-jump rounds) on a mutual-reachability graph of 1.59e9 stored entries. The rounds are the same at every PE
  count.
- **Scaling at 1e8.** From 4 to 32 nodes the time falls by a factor of 5.8 for 8× the nodes (73% parallel
  efficiency). From 2 to 4 nodes it is superlinear, because at 2 nodes the label fetch and pointer jumping are
  memory-bound, so 2 nodes is not a fair baseline.
- **Scaling at 1e7.** From 1 to 8 nodes the time falls by a factor of 5.4 (67% efficiency). 16 nodes gains only
  1.2× more (41% efficiency against 1 node), and at 32 nodes (about 20,000 points per PE) the time rises again: the
  rounds are latency-bound there.
- **Backends.** UCX and libfabric are within 4% of each other.
- **Borůvka only.** These times are one stage. The whole HDBSCAN run scales much less, because the gather and the
  serial extraction on PE 0 do not scale (next table).

### HDBSCAN: all stages (seconds, UCX)

| Stage | 1e7, 1 node | 1e7, 16 nodes | 1e8, 2 nodes | 1e8, 8 nodes | 1e8, 32 nodes |
|---|---|---|---|---|---|
| core distances + kNN matrix | 0.19 | 0.02 | 0.93 | 0.24 | 0.07 |
| transpose + merge (incl. tie keys) | 2.14 | 0.21 | 13.9 | 3.39 | 0.93 |
| core fetch + weights | 0.87 | 0.09 | 4.79 | 1.54 | 0.40 |
| Borůvka | 3.67 | 0.56 | 31.7 | 6.83 | 2.31 |
| gather forest to PE 0 | 0.90 | 0.88 | 10.3 | 10.4 | 10.5 |
| extraction, serial on PE 0 | 3.13 | 3.09 | 48.8 | 48.6 | 47.2 |
| **total** | **10.9** | **4.85** | **110** | **71.0** | **61.4** |

`--ties minmax` drops the tie-key transpose: transpose + merge takes 1.04 s instead of 2.14 s at 1e7 on 1 node.

**Known bottleneck.** At 1e8 points the serial gather and extraction on PE 0 take 58-59 s at every node count,
against 2.3 s for Borůvka on 32 nodes. So the whole run is only 1.8× faster from 2 to 32 nodes (110 s to 61 s),
while the distributed stages (everything before the gather) are 13.8× faster (51.3 s to 3.71 s). At 1e7 points, the
whole run is 2.2× faster from 1 to 16 nodes (10.9 s to 4.85 s), and the distributed stages 7.8× faster.

### HDBSCAN against fast_hdbscan at 1e7 points (one node, identical output)

| | MST | Extraction | End to end |
|---|---|---|---|
| fast_hdbscan 0.3.4, kNN-graph Kruskal, 64 numba threads | 38 s | 50 s | 88 s |
| lamellar-lseda, 16 PEs × (1 + 4 threads), UCX | 6.9 s | 4.0 s | 10.9 s |
| Speed-up | 5.5× | 12× | 8.1× |

Both start from the same kNN graph. fast_hdbscan's MST time is its core distances and Kruskal on the
mutual-reachability edges (`examples/hdbscan/baseline_hdbscan.py`), and its extraction time is
`clusters_from_spanning_tree`. lamellar-lseda's MST time is every stage up to the spanning forest: core
distances and the kNN matrix (0.19 s), transpose and merge with tie keys (2.14 s), core fetch and weights (0.87 s),
and Borůvka (3.67 s). Its extraction time is the gather of the forest to PE 0 (0.90 s) plus the serial extraction
(3.13 s). The stage times are those of the 1e7, 1-node column above.

### Peak memory per PE (GB, VmHWM, including the static Lamellar heap)

| Run | Median PE | PE 0 |
|---|---|---|
| 1e7, 1 node / 16 nodes | 2.71 / 1.54 | 3.36 / 2.55 |
| 1e8, 2 / 4 / 8 / 16 / 32 nodes | 10.5 / 7.45 / 6.07 / 5.36 / 5.07 | 18.1 / 16.1 / 15.4 / 15.2 / 15.0 |
| MNIST HDBSCAN or UMAP, 1 node | 0.62–0.67 | — |

PE 0 holds the gathered forest and runs the extraction, which adds about 10 GB at 1e8.

### UMAP layout, MNIST (200 epochs, one node, layout stage only, median of 3)

| Mode | PE shape | Layout s |
|---|---|---|
| `e1` | 16 × (1 + 4) | 0.63 |
| `e2` | 16 × (1 + 4) / 64 × 1 | 2.00 / 1.82 |
| `e2h` | 16 × (1 + 4) / 64 × 1 | 2.05 / 1.90 |
| `e2he` | 16 × (1 + 4) / 64 × 1 | 4.0 / 5.3 |
| `gs`, 1 / 4 rounds per epoch | 64 × 1 | 2.50 / 4.16 |
| `e3` | 64 × 1 | 2.23 |
| umap-learn 0.6.1 compat layout, 64 numba threads | 1 process | 2.10–2.34 |
| umap-learn 0.6.1 default (0.6) layout, 64 numba threads | 1 process | 0.49–0.57 |

The rows come from two commits of the Lamellar pre-release. The modes measured on both (`e2` 2.00 s, `e1` 0.63 s,
`e3` 2.23–2.24 s at 64 PEs) gave the same times on both. The umap-learn compatibility layout is not reproducible in
parallel; `e1` and `e2` are. The 0.6 layout uses a
different optimizer.

At 70,000 points, uniform negatives touch almost every vertex. `e2` therefore moves about as much data as the
replica `e1`, so `e1` is the faster mode at this size.

## How to

### Build

The crate is its own Cargo workspace (the library and the `dist-tests` package). The toolchain is pinned in
`rust-toolchain.toml` (Rust 1.100.0). The library never selects a Lamellar backend. The `dist-tests` package does:

| `dist-tests` feature | Effect |
|---|---|
| `ucx` | Lamellar's UCX backend (`lamellar/enable-ucx`) |
| `libfabric` | Lamellar's libfabric backend (`lamellar/enable-libfabric`) |
| `rofi` | ROFI backend with PMIx |
| `srun` | Slurm `srun` launcher (`lamellar/srun-launcher`) |

Without features, the binaries use the shared-memory backend and Lamellar's built-in launcher.

```sh
cd lamellar-lseda
cargo build --release -p lamellar-lseda-dist-tests --features ucx,libfabric,srun
# binaries: target/release/lseda-dist, lseda-umap, lseda-hdbscan
```

Library features:
- `rayon` (default): local kernels on the caller's rayon pool; results do not depend on the thread count.
- `lamellar`: the distributed stages.

### Data

The datasets are not part of the repository. `examples/data/fetch_data.py` downloads MNIST and Fashion-MNIST from
OpenML (datasets 554 and 40996, through scikit-learn) into a directory you give it, and writes each as one `uint8`
array of 70,000 × 784 images with its labels, in OpenML's row order (the official 60,000 training images first, then
the 10,000 test images), plus the same rows as uncompressed IDX files for the IDX reader. It prints the SHA-256 of
every file it writes. The original distributions are at <http://yann.lecun.com/exdb/mnist/> and
<https://github.com/zalandoresearch/fashion-mnist>.

```sh
python examples/data/fetch_data.py DATA        # needs scikit-learn and numpy; caches the download in DATA/openml
```

The arrays used for the measurements, as written by `fetch_data.py`, have these SHA-256 sums:

| File | Shape | SHA-256 |
|---|---|---|
| `mnist_X.npy` | 70000 × 784, uint8 | `702af00cf1310d49a5827f4e2dd096aae75e8757bb4b103ff35cf2d75295e0ea` |
| `mnist_y.npy` | 70000, uint8 | `1acd548e15194d03df15d08949c70159e3287b8f9878f5e94c6d9cd56c231a5c` |
| `fmnist_X.npy` | 70000 × 784, uint8 | `0b7b39fe5a7afd6f3c5401deb18c6e33ebd1da2dfe9d61d4f892dd6ae865692c` |
| `fmnist_y.npy` | 70000, uint8 | `529fe5b531d21db2d9eab09bc7eeb6a7abbed7785710c05623ef15d125b08374` |

**Readers.**
- The Rust readers (`src/data/`) read `.npy` (format versions 1–3; u1, i4, u4, i8, f4, f8) and uncompressed
  unsigned-byte IDX files. Gunzip an IDX file first. Note that a single official IDX file holds only the training or
  the test split.
- `--data` must have the same rows, in the same order, as the kNN file.

**Python baselines.** These scripts only call the released packages. `examples/requirements.txt` pins the versions
used for the measurements (umap-learn 0.6.1, pynndescent 0.8.2, fast_hdbscan 0.3.4, numba 0.68.1, numpy 2.4.6,
scipy 1.17.1, scikit-learn 1.9.1; Python 3.11):

```sh
python -m venv venv && venv/bin/pip install -r examples/requirements.txt
```

The fastest umap-learn setting measured on these nodes was `NUMBA_NUM_THREADS=64 NUMBA_THREADING_LAYER=omp`.

```sh
# umap-learn, both pipelines; exports OUT/mnist-compat-knn.npz (the kNN graph), -fuzzy.npz, -init.npy, -emb.npy
python baseline_umap.py main --data mnist_X.npy --name mnist --out OUT
python baseline_umap.py metrics --data mnist_X.npy --emb EMB.npy [--knn K.npz] [--sample 5000]

# synthetic Gaussian mixture with exact kNN: DIR/gm1e7-X.npy, -y.npy, -knn.npz, -gen.json
python baseline_hdbscan.py gen --out DIR --name gm1e7 --n 10000000 --d 4 --clusters 20 --sep 2 --k 15
python baseline_hdbscan.py gen ... --algo ckdtree            # scipy cKDTree; much faster at 1e8 points

# fast_hdbscan reference on the same kNN, and the comparison with a lseda-hdbscan --write output
python baseline_hdbscan.py ref --knn DIR/gm1e7-knn.npz --out REF --name gm1e7 [--reps 3] [--bridge exact --data X.npy]
python baseline_hdbscan.py compare --ref-dir REF --name gm1e7 --ours-mst T-mst.npy --ours-labels T-labels.npy \
       --ours-prob T-prob.npy --out compare.json
```

The library also has an in-place synthetic generator (`data::synth`: Gaussian mixture, Swiss roll), in which every
row is a function of the seed and the row id. The binaries do not expose it.

### Running

```text
lseda-umap --knn-from KNN.npz --name NAME --out DIR [--data X.npy|IDX] [--mode e2|e2h|e2he|e1|gs|e3|ref]
           [--rounds R] [--attract double|sequential] [--epochs N] [--seed S] [--permute SEED|none]
           [--init random|PATH.npy] [--ab A,B] [--fuzzy-check FUZZY.npz] [--metrics S] [--write-emb]
           [--reps K] [--tag TAG] [--batch B] [--max-msg M] [-- <launcher options>]

lseda-hdbscan --knn-from KNN.npz --name NAME --out DIR [--min-samples M] [--min-cluster-size C]
              [--permute SEED|none] [--ties ref|minmax] [--bridge inf|exact --data X.npy [--bridge-max V]]
              [--reps K] [--tag TAG] [--batch B] [--max-msg M] [--write] [-- <launcher options>]

lseda-dist [all | transpose | fuzzy | layout | hdbscan] [-- <launcher options>]
```

**Defaults.**
- `--mode e2`, `--rounds 1`, `--seed 42`, `--permute 1`, `--init random`.
- Epochs as in umap-learn: 500 up to 10,000 points, else 200.
- `--min-samples 10`, `--min-cluster-size 10`, `--ties ref`, `--bridge inf`.

**UMAP options.**
- `--fuzzy-check` compares `sigma`, `rho` and the graph with umap-learn's `*-fuzzy.npz`.
- `--metrics S` computes T, C and P at k = 10 and 15 on `S` query points (needs `--data`).
- `--reps K` repeats the timed stage from the same start.

Examples:

```sh
# one node, shared memory, 4 PEs, Lamellar's built-in launcher
LSEDA_THREADS=4 target/release/lseda-umap --knn-from OUT/mnist-compat-knn.npz --name mnist --out RUNS \
    --mode gs --rounds 4 --init OUT/mnist-compat-init.npy --data mnist_X.npy --metrics 5000 --write-emb \
    -- --pes 4 --lamellae shmem

# 16 nodes x 16 PEs, each PE 1 Lamellar thread + 4 rayon threads on 4 cores
export LAMELLAR_BACKEND=ucx LAMELLAR_THREADS=1 LSEDA_THREADS=4 LAMELLAR_HEAP_MODE=static LAMELLAR_HEAP_SIZE=4G
export UCX_MEM_EVENTS=no   # needed under srun when the binary is built with ucx (see the runtime README)
srun -N 16 --ntasks-per-node=16 --cpus-per-task=4 --cpu-bind=cores --mpi=pmi2 \
    target/release/lseda-hdbscan --knn-from DIR/gm1e8-knn.npz --name gm1e8 --out RUNS --permute none --write
```

**Threads per PE.**
- `LSEDA_THREADS` sets the rayon threads per PE. `lseda-umap` and `lseda-hdbscan` fall back to `LAMELLAR_THREADS`,
  then 1. `lseda-dist` falls back to 1.
- The binaries build the global rayon pool *before* the `LamellarWorld`, so the pool keeps the cores the launcher
  gave the process. A pool built after the world inherits the main thread's single-core binding; see "Threads per
  PE" in the lamellar-solvers README.
- Keep `LAMELLAR_THREADS=1` next to a rayon pool. Lamellar worker threads poll, and on the same 4 cores
  `LAMELLAR_THREADS=4` made the `e2` layout 2.5× slower (4.93 s against 2.00 s).
- `--cpu-bind=cores` is required.

### Outputs

PE 0 prints these lines:
- `PASS`/`FAIL`;
- `DIGEST np=… threads=… <tag>-<what> <16 hex digits>`: a hash of the result's bit patterns, which can be compared
  across runs;
- `LAYOUT …` or `BORUVKA …` with phase times;
- `HDBSCAN … weight=… clusters=… noise=…`.

`DIR/TAG.json` holds the run record. It contains:
- the Lamellar commit (`LSEDA_LAMELLAR_COMMIT` at run time, else at build time) and the backend;
- the PE count and threads;
- the dataset path and SHA-256;
- the parameters and the determinism tier;
- per-stage seconds (maximum over PEs) and the peak RSS of every PE;
- communication counters, metrics and digests.

A record contains host and path information; do not commit records from your own runs.

Files written:
- `lseda-umap --write-emb` writes `TAG-emb.npy`, in original row order.
- `lseda-hdbscan --write` writes:
  - `TAG-mst.npy`: rows `(a, b, w)` in original ids, f64;
  - `TAG-labels.npy`: int64, `-1` for noise;
  - `TAG-prob.npy`: f32.

### Library entry points

- `umap::fit::umap_fit_from_knn`, or the stages `fuzzy_graph_dist`, `layout_setup`, `init_positions` and
  `umap::layout::dist::optimize_dist`.
- `hdbscan::fit::mreach_graph_dist`, `forest_dist`, `bridge_exact` and `gather_edges_root`, then
  `hdbscan::tree::extract`.
- `graph::boruvka::boruvka_msf[_keyed]` and `graph::union_find`.

All distributed functions are collective: every PE calls them in the same order. Drop the communicator and the team
before the world.

## Checks

Run these from `lamellar-lseda/`:

```sh
ci/local-checks.sh                 # every pre-release step
ci/local-checks.sh --list          # the steps and their groups
ci/local-checks.sh --only lint     # one step or group; --skip lint-backends to skip one
```

The steps are toolchain, fmt, build, test, test-no-rayon, lint (clippy with `-D warnings`, with and without the
`lamellar` feature), lint-dist, lint-backends (the dist-tests with `ucx`, `libfabric` and `srun` each), doc, launched
(1-4 PEs × 1 and 3 threads on shared memory; every subcommand passes and the digests agree across threads),
runtime-lock, deny and deny-advisories (`cargo-deny`; skipped with a message if it is not installed).

The distributed tests on 2 nodes × 16 PEs run once per backend:

```sh
# UCX_MEM_EVENTS=no: the binaries are built with ucx, and srun does not set it (the built-in launcher does).
# Without it the libfabric run also fails at start-up.
for be in ucx libfabric; do
  UCX_MEM_EVENTS=no LAMELLAR_BACKEND=$be LAMELLAR_THREADS=1 LSEDA_THREADS=4 \
    srun -N 2 --ntasks-per-node=16 --cpus-per-task=4 --cpu-bind=cores --mpi=pmi2 target/release/lseda-dist all
done
```

Each run prints `PASS` for `transpose`, `fuzzy`, `layout` and `hdbscan`, and these digests at 32 PEs on both
backends:

| Digest | Value | Depends on the PE count |
|---|---|---|
| `layout-e2-r1` | `db2a571309880611` | no (the same at 1–32 PEs) |
| `layout-e2-r3` | `271b6ee8c5902531` | yes |
| `layout-gs-r1` | `48979fe8a7022736` | yes |
| `hdbscan-0-mst` / `-labels` / `-bridges` | `991803c0a928c94f` / `7499f412473ab4d4` / `3abcf39324d6a04c` | no |
| `hdbscan-1-mst` / `-labels` / `-bridges` | `a563c3e03b991ddd` / `dfb3a99366a46566` / `5dec00ca182ab4c1` | no |
| `hdbscan-keyed-mst` | `89176ed9bd94fe13` | no |

The Python baselines are not part of any default check. They need the external packages and the downloaded data.

## Limitations and next steps

**Inputs.**
- The kNN graph must be computed elsewhere. The library's `graph::knn_bruteforce` is serial and meant for small
  inputs and tests.
- Distances are euclidean.
- The Borůvka tie keys assume `d_ij == d_ji` bitwise where both directions are stored.
- At most 2³² − 1 points (`u32` ids).
- The UMAP embedding has at most 8 dimensions.
- UMAP initialization is random or given; spectral initialization is not implemented.

**Methods.**
- The `e2` family is reproducible across PE counts but differs systematically from umap-learn's layout (see
  [Comparison with umap-learn](#comparison-with-umap-learn-061-mnist-fashion-mnist-70000--784-k--15-umap-learns-own-knn)).
  `gs` matches umap-learn, but costs more per round.
- HDBSCAN extraction is serial on PE 0 and dominates at 1e8 points. PE 0 also needs about 10 GB more memory than the
  other PEs there. The next step is a parallel or distributed extraction: linkage from the sorted forest and
  condensing per subtree.
- Borůvka is latency-bound below about 20,000 points per PE.
- Exact bridging is brute force and refuses large forests (`--bridge-max`).

**Validation.**
- At 1e8 points the result equals fast_hdbscan's bitwise (MST, labels and membership strengths).

**Not implemented.**
- The union-find payload is a serial prototype.
- LSA and pLSA, a distributed kNN graph construction (NN-descent), and PLSCAN-style cluster layers are planned.

## References

1. L. McInnes, J. Healy, J. Melville. *UMAP: Uniform Manifold Approximation and Projection for Dimension
   Reduction.* arXiv:1802.03426, 2018.
2. R. J. G. B. Campello, D. Moulavi, J. Sander. *Density-Based Clustering Based on Hierarchical Density
   Estimates.* PAKDD 2013, LNCS 7819, pp. 160–172.
3. L. McInnes, J. Healy. *Accelerated Hierarchical Density Based Clustering.* IEEE ICDM Workshops (ICDMW) 2017,
   pp. 33–42.
4. O. Borůvka. *O jistém problému minimálním* (On a certain minimal problem). Práce Moravské přírodovědecké
   společnosti 3, 1926, pp. 37–58.
5. J. Venna, S. Kaski. *Local multidimensional scaling.* Neural Networks 19(6–7), 2006, pp. 889–899
   (trustworthiness and continuity).

umap-learn (BSD-3-Clause) and fast_hdbscan (BSD-2-Clause) are the behavioural references. The Rust code implements
the published methods and copies no code from either; the Python baselines only call the released packages.

## Licence

This crate is distributed under Battelle's BSD-style licence; see [`LICENSE`](LICENSE) and
[`DISCLAIMER`](DISCLAIMER).
