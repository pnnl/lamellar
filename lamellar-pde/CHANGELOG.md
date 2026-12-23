# Changelog

## Unreleased (ships with the Lamellar 0.9.x point release)

**Experimental.** lamellar-pde ships with the Lamellar 0.9.x repository and release tag as an experimental preview. Its
API may still change, and it is not published (`publish = false`).

- First preview: box-decomposed structured grids and one-sided halo exchange, stencil operators, the time-dependent
  Schrödinger and wave equations, non-homogeneous Dirichlet data, checkpoints that resume on another PE count or
  decomposition, geometric multigrid, and the 2-D Monge-Ampère equation (9-point and wide stencils, a BFO initial
  guess, a discrete convexity check and tabulated-data cases), with verified cases including Painlevé I.
