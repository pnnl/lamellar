# Changelog

## Preview in the Lamellar 0.9.2 repository and tag (2026-12-24; not published)

**Experimental.** lamellar-pde ships with the Lamellar 0.9.2 repository and release tag as an experimental preview. Its
API may still change, and it is not published (`publish = false`).

- First preview: box-decomposed structured grids and one-sided halo exchange, stencil operators, the time-dependent
  Schrödinger and wave equations, non-homogeneous Dirichlet data, checkpoints that resume on another PE count or
  decomposition, geometric multigrid, and the 2-D Monge-Ampère equation (9-point and wide stencils, a BFO initial
  guess, a discrete convexity check and tabulated-data cases), with verified cases including Painlevé I.
- **Changed results:** the Lanczos propagation and the GMRES / FGMRES solves inside lamellar-pde now use the SIMD
  kernels of lamellar-solvers by default (`KrylovOpts::simd`, `LinearOpts::simd`, default true; see its
  changelog). 3 of the 21 pde-dist digests change against the earlier kernels (`ckpt-final`, `painleve1-bvp`,
  `tdse-lanczos`). Every check still passes: the dist-tests' PASS counts are unchanged, and so are the Painlevé I
  oracle's 16 PASS / 22 INFO / 0 FAIL, with the same pole digest. Accuracy is never worse.
  `LAMELLAR_SOLVERS_SIMD=off`, or `simd = false` in the options passed in, reproduces the earlier bits. The other
  solves (CG, multigrid, time stepping) use the faster default kernels with the same bits.
- Multigrid coarse levels: `mg::agglomerated_hierarchy` / `agglomerated_levels` agglomerate the coarse levels onto
  a sub-team, and then one PE, once a level would have fewer than 8³ points per PE (`Agglomeration`: `min_local`
  512, `target_local` 512), coarsen serially to the end and solve the coarsest grid with a dense LU
  (`GmgOpts::coarse_direct`, 512 points). The result is bitwise that of the serial hierarchy, on every PE count.
- **Changed defaults:** `GmgOpts::default()` now has `agglomerate = Some(Agglomeration::default())` and
  `coarse_direct = 512`.
  - `serial_hierarchy`, and `hierarchy` on one PE, solve a coarsest level of at most 512 points directly.
  - `hierarchy` and `grid_levels` never agglomerate (their `build` closure is given no team).
  - The Monge-Ampère initial guess uses `agglomerated_hierarchy`; the 9-point Jacobian's hierarchy does not (its
    coarse coefficients are read from the fine level on the same PE).
  - The opt-out `GmgOpts::default().with_agglomerate(None).with_coarse_direct(0)` reproduces the earlier results
    bitwise.
  - `cases::monge_ampere::run_with` takes the multigrid options.
- Multigrid fine-level kernels: the red-black update runs row by row (no per-point index division or
  colour test), the prolongation keeps a fine point's terms in a stack buffer (no allocation per point), and the
  level loops step the multi-index instead of dividing; the same bits as before.
- `mg::agglomerated_levels_injected` / `agglomerated_hierarchy_injected` (with `LevelBuild`): the agglomerated
  hierarchy for operators made from a fine-level field, which is injected onto every level (also onto sub-teams and
  one PE). `MongeAmpere9::gmg` uses it, so the 9-point Jacobian's hierarchy is agglomerated with the defaults and its
  V-cycle equals the serial one bitwise on every PE count.
- `mg::Smoother::Chebyshev` (an option; the default smoother is unchanged): the degree-`k` Chebyshev polynomial in
  `D^{-1} A` on `[lower λ, upper λ]` (defaults 2, 0.1, 1.1), with `λ` estimated once per level at setup by Lanczos on
  `D^{-1/2} A D^{-1/2}` (Hermitian levels with a positive diagonal only; others are refused) or, when the caller
  asserts a real positive spectrum, by power iteration (`ChebyshevBound::Power`). `mg_bench smoother=cheb`, and
  `PDE_MA_SMOOTHER` for `pde-dist ma-scale`.
- Monge-Ampère: `cases::monge_ampere::Spec::new` defaults Newton's relative tolerance to `1e-8`
  on the 9-point scheme (was `1e-10`; the wide stencil keeps `1e-10`). From `n = 1023` on `1e-10` is below the
  rounding floor of the 9-point residual and the line search failed; `1e-8` converges up to `n = 4095`. `n = 8191`
  still needs `Spec::with_rtol(1e-7)` or looser. Results of `pde-dist ma` and of the 9-point cases change at the
  tolerance level (the error is the discretization error either way). `ChebyshevBound::Power` is documented as the
  caller-asserted real-spectrum bound for non-Hermitian levels.
- `pde-dist ma-scale N [RTOL|-] [nine|wide1|wide2]` also runs the wide stencil and prints the final residual. The
  wide stencil's Newton tolerance stays `1e-10`: measured from `n = 255` to `2047`, `1e-10` and `1e-8` behave alike.
  From `n = 1023` on, its semismooth Newton reaches the 60-step limit whatever the tolerance; the documentation
  records the loosest tolerances that converge (`1e-4` at `n = 1023`, `1e-3` at `n = 2047`).
