# rofi-sys #

This system crate provides Rust language bindings (via the use of Bindgen) to the Rust-OFI library.

## Dependencies

**rofi-sys** has the following dependencies:

* gcc 4.8.5
* openmpi 2.1.1
* clang 5.0.1
* rust-ofi 0.4


The **OFI_DIR** environment variable must be specified with the location of the OFI installation.

The **ROFI_DIR** environment variable must be specified with the location of the Rust-OFI installation.

## Provenance of `rofi/`

`rofi/` is a build copy of ROFI, not an independently edited source tree. The source of truth is [`communication_frameworks/rofi`](../rofi). `rofi/` here mirrors its hand-written files (`src/`, `tests/`, `configure.ac`, every `Makefile.am`, the docs inputs, `uthash/` and `README.md`) and adds the generated autotools output (`configure`, `Makefile.in`, `aclocal.m4`, `ltmain.sh`, `m4/`, ...). That output is why neither `build.rs` nor the published crate needs `autoreconf` (or `autotools::Config::reconf`) at build time. Do not edit the mirrored files here.

To change ROFI, edit it in `communication_frameworks/rofi`, then run from this crate:

```
tools/sync-rofi.sh               # copy changed files into rofi/
tools/sync-rofi.sh --regenerate  # also re-run autoreconf (needed after a configure.ac / Makefile.am change)
tools/sync-rofi.sh --check       # verify nothing has drifted; exits non-zero otherwise
```

`rofi/.autotools-stamp` records a hash of `configure.ac` and every `Makefile.am` as of the last time the generated files were produced, and `--check` fails if those change without a `--regenerate`. `--regenerate` needs Autoconf, Automake and Libtool; the checked-in files were generated with Autoconf 2.69, and a different version will show up as extra churn in `git diff`.

The generated files first came from upstream [pnnl/rofi](https://github.com/pnnl/rofi) commit [`d112544`](https://github.com/pnnl/rofi/commit/d112544) (which already includes an `AM_MAINTAINER_MODE` fix and a `make dist` completeness fix) by running `autoreconf -ivf && ./configure && make dist`. Upstream never published an official "make dist" release tarball (no tag carries a dist asset), so this is not an official release artifact.

The tarball's `uthash/` subdirectory (a single-header hash table, vendored upstream as plain files rather than a submodule) has its `include -> src` symlink dereferenced into a real directory copy by `make dist`; contents are identical either way and no build-flag changes were needed.

The nested `libfabric` submodule has been removed entirely — `build.rs` never reads from a local `libfabric/` path; it gets libfabric only through the `lamellar-libfabric-sys` Cargo dependency (`DEP_OFI_ROOT`).

## Choosing which ROFI is used

Each `rofisys` release bundles one ROFI. `rofisys` 0.5.2 bundles the ROFI that shipped with lamellar 0.9.1; fixes to
ROFI ship as later `rofisys` releases, and ROFI's C API (`rofi.h`) stays the same across them, so lamellar builds
against any of them. lamellar asks for `rofisys = "0.5.2"`, which Cargo reads as "0.5.2 or a later 0.5.x". Ways to
choose, in your application:

1. **Pin a release.** Add `rofisys` to your application's own `[dependencies]` with an exact version; Cargo then
   uses that version for lamellar as well:

   ```toml
   rofisys = "=0.5.2"   # the ROFI of lamellar 0.9.1
   ```

   Or, without editing `Cargo.toml`, record the version in `Cargo.lock`: `cargo update -p rofisys --precise 0.5.2`.
   `cargo tree -i rofisys` shows which one is in use.
2. **A prebuilt ROFI.** Set `ROFI_DIR` to a ROFI install prefix (with `include/rofi.h` and `lib/librofi.a` or
   `lib/librofi.so`); the bundled copy is then not built. The build prints which provider that library was compiled
   for. With `rofisys` 0.5.2, changing or unsetting `ROFI_DIR` after a build is not noticed: run
   `cargo clean -p rofisys` first (later releases rebuild by themselves).
3. **This repository's ROFI** (development): patch `rofisys` to this directory, on the command line

   ```bash
   cargo build --config 'patch.crates-io.rofisys.path="<path-to>/communication_frameworks/rofi-sys"'
   ```

   or in a `[patch.crates-io]` section of your application's `Cargo.toml`. The patch only matches while the
   version in this crate's `Cargo.toml` satisfies your requirement (an `=0.5.2` pin and a 0.5.3 tree do not match,
   and Cargo warns that the patch is unused). Cargo records the patched path in `Cargo.lock`.

## PMIx Support

Building with the `pmix` feature vendors PMIx through Lamellar's `pmix-sys` crate, which in turn builds the bundled `openpmix-src` tree and passes the resulting install root into ROFI's `configure --with-pmix` path.

Example:

```bash
cargo build --features pmix
```

If `ROFI_DIR` is unset, `rofi-sys` also builds the bundled ROFI source tree and configures `pmi-simple` to use the vendored PMIx backend.

## Private PMI symbols

The bundled wire-PMI1 and PMIx-backed shims export `rofi_pmi_*` and
`rofi_pmiu_*`, not the application's `PMI_*`/`PMIU_*` ABI. This permits ROFI to
be linked alongside an independently selected PMI1 or PMI2 client. ROFI's
public C API is unchanged. The shim's headers are internal and are not installed
as a general-purpose `pmi.h`; applications should use their selected client's
headers and initialization/finalization contract.

Rebuild an older prebuilt `ROFI_DIR` installation from the current ROFI source
to obtain symbol isolation. An existing installation with global PMI symbols
retains its old ABI and can still interpose another client; choosing such a
prefix does not retrofit isolation into that binary. Verify both static and
shared shim artifacts with:

```bash
python3 -I tools/check-pmi-namespace.py /prefix/lib/libpmi_simple.a
```

ROFI initializes/finalizes only its private shim. The PMIx-backed shim retains
PMIx's own reference-counted initialization contract. The wire shim uses the
PMI connection only when the ROFI backend is actually initialized; merely
linking another backend must not initialize that shim. Independent wire clients
must not concurrently initialize and consume the same `PMI_FD`; symbol
isolation does not multiplex a single process-manager stream. Lamellar's backend
selection initializes ROFI's private client or the UCX/OFI-selected client, not
both wire clients together.

`tools/test-pmix-pmi-ownership.c` checks that private shim initialization is
idempotent and its finalization leaves an independent PMIx reference usable,
in both parent-first and shim-first initialization orders. Compile it against
the built private shim and matching PMIx, then launch under PRRTE on compute
nodes.

## Provider (fabric) selection

ROFI is compiled for one libfabric provider, `verbs` (default) or `cxi` (HPE Slingshot), chosen when its `configure` runs
(`--with-ofi-provider`). `rofi-sys` makes that choice, in this order:

1. the `cxi` feature (Lamellar exposes it as `rofi-cxi`);
2. the `ROFI_OFI_PROVIDER` environment variable: `verbs`, `cxi` or `auto`;
3. auto-detection: `cxi` if the libfabric being built against installs `rdma/fi_cxi_ext.h`, else `verbs`. When both
   providers are available, cxi is the default and the build prints how to get verbs (`ROFI_OFI_PROVIDER=verbs`).

The CXI build fails early, with a message, if `rdma/fi_cxi_ext.h` is missing from that libfabric. The bundled ROFI is
also given the libfabric version through `--with-ofi-version` (from `lamellar-libfabric-sys`) instead of asking
`pkg-config`, so a custom `OFI_DIR` is not confused with a system libfabric.

The crate exports the result as `rofisys::OFI_PROVIDER` (`"verbs"` or `"cxi"`). The C library also defines
`rofi_compiled_provider()` and exactly one of the marker functions `rofi_built_for_provider_verbs` /
`rofi_built_for_provider_cxi`. With a prebuilt ROFI (`ROFI_DIR`), the build reads those markers from the library with
`nm` to learn what it was built for (older libraries without markers are recognized by their CXI-only functions); if the
feature or variable asks for the other provider it warns and uses the prebuilt one as is.

Examples:

```bash
cargo build --features cxi                        # force CXI
ROFI_OFI_PROVIDER=verbs cargo build               # force verbs, even if the libfabric has CXI
```

## Debug Support

Building with the `debug` feature passes `--enable-debug` to the bundled ROFI `configure` step, enabling ROFI runtime debug logging and debug-friendly compile flags.

Example:

```bash
cargo build --features debug
```

## Authors

Current Team Members

* **Mark Raugas**, PNNL
* **Ryan Friese**, PNNL

Past Team Members

* **Roberto Gioiosa**

## License

This project is licensed under the BSD License - see the [LICENSE](LICENSE) file for details.

## Acknowledgments

This work was supported by the High Performance Data Analytics (HPDA) Program at Pacific Northwest National Laboratory (PNNL),
a multi-program DOE laboratory operated by Battelle.
