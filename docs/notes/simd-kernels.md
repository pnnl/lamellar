---
title: SIMD kernels in lamellar-solvers
parent: Technical notes
nav_order: 2
---

# SIMD kernels in lamellar-solvers
{: .no_toc }

1. TOC
{:toc}

---

## Where the time goes

The Krylov time propagators and GMRES in [lamellar-solvers](../packages/solvers.md) spend most of their local
time in a few vector kernels: dot products of one vector against many (orthogonalization against up to 30
basis vectors), norms, and combinations `w -= sum_j c_j v_j`. The crate requires that results do not depend on
the thread count or on how work is split, and that the distributed solve gives the same bits as the serial one.
So every sum has a fixed order: elements in order within fixed 8192-element chunks, then chunk partials in chunk
order.

The 0.9.2 kernels speed these loops up in two steps that keep that rule.

## Step 1: blocked kernels, same bits

The blocked kernels are safe Rust with no intrinsics, and they produce **bitwise the same results** as the
earlier scalar loops:

- Multi-vector dots and combinations process 4 vectors per pass over a chunk, with one accumulator per vector,
  so each element of `w` is loaded once per 4 vectors.
- One-vector reductions sweep 4 chunks side by side with one accumulator per chunk: the same per-chunk sums,
  computed together.
- Long vectors that would alias in the cache (allocated alike, so their addresses are congruent modulo a large
  power of two) are swept with a fixed offset between them. This changes when each term is added, not the order
  of any sum. Small numbers of large vectors are swept one at a time, as before.
- Accumulators start from the same neutral element as `Iterator::sum` (`-0.0`), so even signed zeros match.

**How the bits were checked.** The earlier kernels are kept verbatim as test-only reference code, and
differential tests compare every kernel bit for bit against them: lengths around the chunk, block and offset
thresholds, many vector counts, serial and thread-parallel, and inputs with zeros of both signs, infinities,
subnormals and NaNs (compared as NaN, since Rust does not specify NaN payloads). Rayon pools of several sizes
give the serial bits. End to end, the distributed test digests and the two-node runs on UCX and libfabric are
unchanged.

**Effect.** On one AVX2-capable x86-64 node (16 PEs x 4 threads), at 2^19 to 2^23 elements per PE, the Krylov
propagation took roughly 0.72-0.80x of the earlier time, except at exactly 2^21 elements per PE, where it was
about 2% slower (the same with the earlier loop shapes, so not caused by the blocking). GMRES(30) took roughly
0.71-0.75x, and 0.88-0.96x at exactly 2^22 and 2^23. Two-node runs on UCX and libfabric showed similar ratios.

## Step 2: SIMD with a fixed lane order

The SIMD reductions change the summation order, but to a **fixed** order that does not depend on the machine:

- Real reductions use 16 lanes (element `w` goes to lane `w mod 16`); complex dots use 8 lanes of pairs. The
  tail is zero-padded and the lanes are combined by a fixed reduction tree.
- The lane order is written twice: as a **safe Rust model** (no `unsafe`, which the compiler already turns
  into packed SSE2), and as **AVX2 code** using intrinsics, the crate's only `unsafe` code, in one module with a
  safety comment on each block. Tests check that the AVX2 code and the safe model give the same bits, at aligned
  and unaligned offsets and with special values. There are two sum variants, with and without fused
  multiply-adds, and each AVX2 variant matches its own safe model.
- The results are therefore deterministic and independent of the thread count and the CPU, but they are not the
  same bits as step 1. Measured against a double-double reference, they were never less accurate than step 1, and
  norms were 5-10x more accurate (16 partial sums instead of one chain).

On the same nodes, the SIMD reductions are a further 1.2-1.5x faster than step 1 at memory-bound sizes, and
more in cache. End to end, the Krylov propagation with AVX2 and FMA took 0.64-0.79x of the time before
step 1, and GMRES with AVX2 0.51-0.68x (one node, 16 PEs x 4 threads, 2^19 to 2^23 elements per PE; 0.70x and
0.60x at 32 PEs on two nodes).

## Defaults in 0.9.2

- The Krylov propagator and GMRES / FGMRES have a `simd` option, **on by default**. The Krylov propagator uses the
  AVX2 + FMA sums; GMRES uses the AVX2 sums without FMA. The other solvers use the default kernels.
- `simd = false` gives the step 1 kernels: bitwise the results of the non-SIMD code.
- On a CPU without AVX2 (or without FMA, for the Krylov propagator), and on targets other than x86-64, `simd = true`
  falls back to `simd = false`: the step 1 kernels, with their bits and speed. Rank 0 prints one warning per job,
  which `LAMELLAR_SOLVERS_SIMD_WARNING=0` silences, and the solver statistics record `off`.
- The safe models of the lane sums (`lanes`, `lanes-fma`) give the bits of the AVX2 code on any CPU, but more
  slowly. They run only when `LAMELLAR_SOLVERS_SIMD` names them, for example to reproduce the SIMD results on
  another machine.
- The environment variable `LAMELLAR_SOLVERS_SIMD` (`off`, `lanes`, `avx2`, `lanes-fma`, `avx2-fma`)
  overrides the option for every solver in the process.

## Reproducing

From a clone, in [`lamellar-solvers/`](https://github.com/pnnl/lamellar/tree/master/lamellar-solvers):

```sh
cargo test --release                 # includes the differential (bitwise) tests and the SIMD-vs-model tests
ci/local-checks.sh                   # every pre-release step; --list shows them
```

The [CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-solvers/CHANGELOG.md) records the measured speedups and the test cases whose
digests change with SIMD.
