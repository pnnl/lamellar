# Changelog

## 0.1.0 (unreleased)

First release.

- `krylov`: Lanczos propagation (`Evolution::Unitary`, `Evolution::Diffusive`) with the leading-term error estimate
  (optionally guarded at `0.9 tau` and `0.75 tau`), bisection step control with a progress check, dense output,
  `Reorth::Full2` and `Reorth::Adaptive`, resumable runs (`evolve_resumable`, `Cursor`, `StepEnd`), statistics split
  into deterministic counters and timings, collective error agreement.
- `linalg::tridiag`: `ImplicitQl` (implicit QL with Wilkinson shifts, power-of-two prescaling, stable ordering) behind
  `SymTridiagEigen`.
- `comm`: `Comm`, `SerialComm`, `TeamComm` (feature `lamellar`): the crate's own fixed-order all-reduce by gets, a left
  fold in PE order, with all-gather up to 4096 words and reduce-scatter plus all-gather above; `f64` sum and `u64`
  sum / max / or on the same path; `check_agreement`, `broadcast_u64`, `any_failed`, `any_of`.
- `layout`: `Partition` (arbitrary offsets, `from_local_rows`), `BlockLayout`.
- `dist` (feature `lamellar`): `HaloPlan`, `Halo<T>` with a configurable row width, `with_published`, bounded gets,
  `gather_to_root`.
- `checkpoint`: two-slot and one-slot protocols, CRC-32C and lengths on every file, times and options hashes,
  `VCHUNK` in the manifest, `LATEST` written last, directory fsync, stale temporary cleanup, shared-directory check,
  collective refusal; `write_blocks` / `load_blocks` for other element types.
