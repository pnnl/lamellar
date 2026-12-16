# libfabric-src

This crate vendors the official [libfabric](https://github.com/ofiwg/libfabric) release tarball (v2.8.0 — the pre-generated "make dist" tarball from GitHub Releases, not a git checkout) under `libfabric/`, copies it into `OUT_DIR`, and invokes Autotools to build the chosen configuration (shared or static) while honoring an optional `OFI_DIR` override. Because the vendored tree came from the tarball, `configure` is already generated, so no `autogen.sh`/`autoreconf` step is run and no Flex/Autoconf/Automake/Libtool toolchain is required on the build machine. The build helper also bundles wrapper generation for inline functions so the Rust bindings in `libfabric-sys` can link to them.

Unlike PMIx/PRRTE's Sphinx docs bundle, this crate does **not** strip the tarball's `man/` pages: they're wired as an unconditional prerequisite of the generated `install` target with no configure-time opt-out, so removing them would break `make install`.

## Release provenance and local changes

- Upstream: [libfabric 2.8.0 release](https://github.com/ofiwg/libfabric/releases/tag/v2.8.0), official `libfabric-2.8.0.tar.bz2` asset.
- Archive SHA-256: `5de7687d2d097bcb79b7520d34cf5ebc111aa4b36e37c4266cbbd73750f39951`; SHA-512: `0f150407bd35e00b6cfb0389be3786f6ef8ad7e96245e53abd5fa1630a568dcbbda2e9ca7492af3e616550f08f886526d1a07a248e0c0ba34c938b77981bcaa7` (verified against the release asset digest and the checksum published on the release page).
- `configure.ac` retains Lamellar's `AM_MAINTAINER_MODE` guard. Generated Autotools files were regenerated once with `autoreconf -ivf` to make normal builds independent of checkout/copy timestamps. Build consumers do not need to regenerate them.
- `prov/rxm/src/rxm_cq.c` retains Lamellar's collective-peer completion fix for SAR and rendezvous receives/sends (ported from `ad037dd7`): internal collective transfers complete through their callback rather than application CQ/counters, including when `FI_COMPLETION` was not requested.
- Upstream 2.7 includes the allocation-outside-monitor-lock fix formerly backported from `d27cfffdced9`, so that header/tree backport is no longer carried. One safety adjustment remains in `prov/util/src/util_mr_cache.c`: allocate the spare tree node directly instead of popping the tree free list without `mm_lock`. Upstream 2.8 serializes the tree free list under its own `free_list_lock`, which makes this adjustment redundant; it is still carried until the 2.8 soak shows it can be dropped.

Native build/install artifacts live under a versioned `OUT_DIR/libfabric-<version>/` directory so upgrading does not reuse stale sources, headers or configure state from the old release. `OFI_DIR` still selects an external installation unchanged.

## Upgrade validation

The 2.7.0 default was checked with a combined-backend `release-dev` runtime build
(including ROFI/PMIx), generated 2.7 bindings, a wrapper unit test, and 48 standard
two-node/four-PE correctness cases across the six supported network backends.
Small world/subteam collective outputs matched the preceding reference.

The compact `large_collective_protocol_test` runs three assertion-checked rounds
of sum, gather, broadcast and in-place sum with 32 KiB contributions. All four OFI
backends passed at default settings and with explicit eager/SAR thresholds for
SAR, rendezvous-read and rendezvous-write (16 runs total). Protocol-limit logging
confirmed 1 KiB eager and either 1 MiB SAR or 2 KiB SAR limits in the forced cases.
This is bounded correctness coverage, not a throughput comparison or proof of
every provider/feature combination. Shared-library builds and external `OFI_DIR`
installs were not revalidated in this refresh.

An enabled memhooks MR-cache check on two compute nodes also completed 1,200
registrations/unregistrations per node with four concurrent threads, unmaps and
allocator trimming, with cache-search/notification statistics confirming that the
cache was active. It is not an exhaustive concurrency proof.

The large-message regression exposed a pre-existing UCX/UCX-opt in-place
all-reduce error at 32 KiB, reproduced with the preserved executable from before
this libfabric refresh. A separate runtime fix now declares UCC's in-place flag
instead of passing overlapping slices to ordinary all-reduce. The expanded
regression passed on both UCX backends after that fix; this is not attributed to
the vendor update.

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