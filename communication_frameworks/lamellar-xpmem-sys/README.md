# lamellar-xpmem-sys

This system crate exposes the [XPMEM](https://github.com/hjelmn/xpmem) user-space C API (`xpmem_make`, `xpmem_get`, `xpmem_attach`, `xpmem_detach`, `xpmem_release`, `xpmem_remove`, `xpmem_version`) to Rust through `bindgen`, so that Lamellar can map memory between processes on the same node without copies. Nothing in the runtime uses it yet; it is pulled in by the `enable-xpmem` feature of `lamellar`.

## Kernel module requirement

XPMEM is a kernel module plus a thin library that talks to it through `/dev/xpmem`. **This crate only builds the user-space library.** The module must be loaded on every node the program runs on (check `ls /dev/xpmem`, `cat /sys/module/xpmem/version`). Without it `xpmem_version()` returns -1 and every other call fails; the calls are `unsafe` raw bindings and nothing is checked for you. The kernel-module and library versions should match their major/minor series.

## Vendored source (`xpmem/`)

Verbatim copies of `lib/libxpmem.c`, `include/xpmem.h`, `include/xpmem_internal.h`, `COPYING`, `COPYING.LESSER`, `AUTHORS` and `README` from `hjelmn/xpmem` master, commit `8ef21a81de33397352c9d8973b0d3102c84c139a` (2026-02-18). Upstream has no release after v2.6.3 (2016) and publishes no tarballs, so this is a pinned git snapshot. `xpmem.h` is self-contained apart from the Linux uapi headers (`linux/types.h`, `asm/ioctl.h`).

Upstream's autotools build also configures the kernel module and requires kernel sources, so unlike `lamellar-ucx-sys` this crate compiles the single `libxpmem.c` directly with the `cc` crate and links it statically (`libxpmem.a`, position independent). No autotools, kernel headers or root rights are needed. The library is LGPL-2.1 (see `xpmem/COPYING.LESSER`); the binding glue in this crate is under `LICENSE`.

## Using a system install

- `--features system`, or setting `XPMEM_DIR=<prefix>` (expects `include/xpmem.h` and `lib{,64}/libxpmem.so`), links the system library dynamically instead (with an rpath). Without `XPMEM_DIR` the crate tries `pkg-config` (`cray-xpmem`, then `xpmem`) and finally a bare `-lxpmem` with `xpmem.h` on the default include path.
- Downstream build scripts can read `DEP_XPMEM_INCLUDE` and `DEP_XPMEM_ROOT`.

## Example

```
cargo run --example roundtrip
```

prints `xpmem_version()` and, if `/dev/xpmem` exists, makes, gets and attaches a region inside the current process and reads it back; otherwise it prints `SKIP` and exits 0.
