# libfabric-src

This crate vendors the official [libfabric](https://github.com/ofiwg/libfabric) release tarball (v2.8.0 — the pre-generated "make dist" tarball from GitHub Releases, not a git checkout) under `libfabric/`, copies it into `OUT_DIR`, and invokes Autotools to build the chosen configuration (shared or static) while honoring an optional `OFI_DIR` override. Because the vendored tree came from the tarball, `configure` is already generated, so no `autogen.sh`/`autoreconf` step is run and no Flex/Autoconf/Automake/Libtool toolchain is required on the build machine. The build helper also bundles wrapper generation for inline functions so the Rust bindings in `libfabric-sys` can link to them.

Unlike PMIx/PRRTE's Sphinx docs bundle, this crate does **not** strip the tarball's `man/` pages: they're wired as an unconditional prerequisite of the generated `install` target with no configure-time opt-out, so removing them would break `make install`.

## Release provenance and local changes

- Upstream: [libfabric 2.8.0 release](https://github.com/ofiwg/libfabric/releases/tag/v2.8.0), official `libfabric-2.8.0.tar.bz2` asset.
- Archive SHA-256: `5de7687d2d097bcb79b7520d34cf5ebc111aa4b36e37c4266cbbd73750f39951`; SHA-512: `0f150407bd35e00b6cfb0389be3786f6ef8ad7e96245e53abd5fa1630a568dcbbda2e9ca7492af3e616550f08f886526d1a07a248e0c0ba34c938b77981bcaa7` (verified against the release asset digest and the checksum published on the release page).
- `configure.ac` retains Lamellar's `AM_MAINTAINER_MODE` guard. Generated Autotools files were regenerated once with `autoreconf -ivf` to make normal builds independent of checkout/copy timestamps. Build consumers do not need to regenerate them.
- `prov/rxm/src/rxm_cq.c` retains Lamellar's collective-peer completion fix for SAR and rendezvous receives/sends (ported from `ad037dd7`): internal collective transfers complete through their callback rather than application CQ/counters, including when `FI_COMPLETION` was not requested.
- `prov/util/src/util_mr_cache.c` is pristine upstream. Earlier drops allocated the MR cache's spare tree node directly instead of popping the tree free list without `mm_lock`; upstream 2.8.0 serializes that free list under its own `free_list_lock` (`ofi_rbnode_alloc`/`ofi_rbnode_free` in `src/tree.c`, upstream commit `e7aa7893` "prov/util: Serialize rbnode free_list access under free_list_lock"), so the adjustment was dropped.
- The static build passes `--enable-embedded` (no ELF symbol versioning, so the archive links into Rust binaries) and `--without-uring` (the archive records no `-luring` dependency, and io_uring only serves the socket-based providers); see `src/lib.rs`.

Native build/install artifacts live under a versioned `OUT_DIR/libfabric-<version>/` directory so upgrading does not reuse stale sources, headers or configure state from the old release. `OFI_DIR` still selects an external installation unchanged.

## Upgrade validation

The 2.8.0 drop (from 2.7.0) was checked with a combined-backend `release-dev`
runtime build (ROFI/PMIx and the libfabric backends), regenerated 2.8 bindings
(all API changes that reach the bindings are additive; `fi_ep_attr` gained the
work-request limits, filled with 0 under the `ofi_ep_max_wr_size` cfg), and the
library unit tests. On a verbs InfiniBand cluster:

- the standard correctness set on two nodes on all four libfabric-based backends,
  plus 4- and 8-node regression and stress lists, over a 24-hour soak (3,216 runs,
  no failures and no node issues);
- the `large_collective_protocol_test` (32 KiB sum/gather/broadcast/in-place sum)
  at default settings and with forced SAR, rendezvous-read and rendezvous-write
  thresholds, which exercises the carried `rxm_cq.c` change on 2.8's changed
  SAR/rendezvous paths;
- an MR-cache churn check (dynamic heap, an 8-entry cache, mmap-backed allocations
  trimmed on free) with both the memhooks and uffd monitors, with cache statistics
  confirming the cache was active; this covers dropping the `util_mr_cache.c`
  adjustment;
- a two-node performance A/B against 2.7.0: fine-grained gets are 10-20% faster
  (RxM now reuses the application's memory registration for RMA), the other
  fine-grained, active-message and collective metrics (including the `histo`
  example, measured with both libfabric releases built from one tree) are
  unchanged within run-to-run noise.

This is bounded coverage, not a proof of every provider/feature combination.
Shared-library builds and external `OFI_DIR` installs were not revalidated in this
refresh. The cxi provider is only built when the libcxi headers are present.

## Usage

`libfabric-sys` and other downstream crates depend on this helper indirectly through the build script. No direct dependency is necessary: cargo sets `libfabric-src` as a build dependency, and it prints the `include`/`lib` paths for upstream binding generation.


STATUS
------
Libfabric-src has been developed as part of the Lamellar project and is still under development, thus not all intended features are yet
implemented.

CONTACTS
--------

Current Team Members

Ryan Friese           - ryan.friese@pnnl.gov 

Past Team Members

Polykarpos Thomadakis

## License

This project is licensed under the BSD License - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

This work was supported by the High Performance Data Analytics (HPDA) Program at Pacific Northwest National Laboratory (PNNL),
a multi-program DOE laboratory operated by Battelle.