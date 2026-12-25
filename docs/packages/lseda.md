---
title: lamellar-lseda
parent: Packages
nav_order: 3
---

# lamellar-lseda

Large-scale exploratory data analysis on Lamellar: a distributed UMAP layout and HDBSCAN clustering computed
from a k-nearest-neighbour (kNN) graph.
{: .fs-5 .fw-300 }

Source: [`lamellar-lseda/`](https://github.com/pnnl/lamellar/tree/master/lamellar-lseda) ·
API: [docs.rs/lamellar-lseda](https://docs.rs/lamellar-lseda) (from the 0.9.2 release)

{: .note }
Experimental; its API may change in any release. ("EDA" means exploratory
data analysis, not electronic design automation.)

## Install

```sh
cargo add lamellar-lseda --features lamellar   # `lamellar` enables the distributed stages
```

The application selects Lamellar's backend and launcher features; the crate never does.

## How it works

The rows of the kNN graph are distributed over the PEs of a Lamellar team, and each PE reads only its own rows
from an `.npz` file. Communication goes through the `Comm` collectives and halo row fetches of
[lamellar-solvers](solvers.md). The kNN graph itself is an input, computed elsewhere (for example by umap-learn
or an exact search).

- **UMAP**: fuzzy simplicial set construction, symmetrization, and the layout optimization. The default layout
  mode gives the same bits at every thread count, and with one round per epoch also at every PE count.
- **HDBSCAN**: core distances, a minimum spanning tree by Borůvka's algorithm, and cluster extraction.

Results are validated against the reference Python packages umap-learn and fast_hdbscan; the crate's README
records the comparisons and the exact package versions used.

## Limitations

- The kNN graph must be computed elsewhere; distances are euclidean.
- The UMAP embedding has at most 8 dimensions; spectral initialization is not implemented.
- HDBSCAN cluster extraction currently runs on one PE, which limits how far the whole HDBSCAN run scales.

## References

1. L. McInnes, J. Healy, J. Melville. *UMAP: Uniform Manifold Approximation and Projection for Dimension
   Reduction.* [arXiv:1802.03426](https://arxiv.org/abs/1802.03426), 2018.
2. R. J. G. B. Campello, D. Moulavi, J. Sander. *Density-Based Clustering Based on Hierarchical Density
   Estimates.* PAKDD 2013.
3. L. McInnes, J. Healy. *Accelerated Hierarchical Density Based Clustering.* IEEE ICDM Workshops 2017.
