---
title: Getting started
nav_order: 2
---

# Getting started
{: .no_toc }

1. TOC
{:toc}

---

## Requirements

- **Rust 1.100 or newer** (edition 2024), on the stable toolchain. Install Rust with [rustup](https://rustup.rs/).
- **Native libraries for clusters.** The network backends build their own copies of UCX, libfabric, PMIx and
  PRRTE by default, or use a system install. See
  [NATIVE_DEPENDENCIES.md](https://github.com/pnnl/lamellar/blob/master/NATIVE_DEPENDENCIES.md).
- **A launcher for clusters**, such as `prterun` (built in by default), `srun`, or `mpirun`.

## Install

Add Lamellar to your `Cargo.toml` from [crates.io](https://crates.io/crates/lamellar):

```toml
[dependencies]
# Workstation or single node (local and shared-memory backends):
lamellar = "{{ site.lamellar_version }}"

# Cluster: add a network backend
# lamellar = { version = "{{ site.lamellar_version }}", features = ["enable-ucx"] }
```

A first program, which runs an active message on every PE:

```rust
use lamellar::ActiveMessaging;

#[lamellar::AmData(Debug, Clone)]
struct Hello {
    from_pe: usize,
}

#[lamellar::am]
impl LamellarAM for Hello {
    async fn exec(self) {
        println!("Hello on PE {} of {}, from PE {}", lamellar::current_pe, lamellar::num_pes, self.from_pe);
    }
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    world.spawn_am_all(Hello { from_pe: world.my_pe() }).block();
}
```

Build it with `cargo build --release`, then run 4 PEs on one machine over shared memory (launcher options go
after `--`):

```sh
./target/release/my_app -- --pes 4 --lamellae shmem
```

More examples are in
[`lamellar-runtime/examples`](https://github.com/pnnl/lamellar/tree/master/lamellar-runtime/examples), and
every example in the [docs.rs documentation](https://docs.rs/lamellar) is a valid Lamellar program.

## Choosing a backend

A *backend* (in Lamellar's terms, a *lamellae*) carries the communication between PEs. Enable one or more with
Cargo features, then pick one at run time with `LAMELLAR_BACKEND=<name>` (or `--lamellae <name>` with
`#[lamellar::main]`).

| Backend | Cargo feature | Runs on | Status |
|---|---|---|---|
| `ucx` | `enable-ucx` | many nodes | Supported. Recommended on InfiniBand; picked first when several are compiled in |
| `libfabric` | `enable-libfabric` | many nodes | Supported |
| `rofi_c` | `enable-rofi-c` | many nodes | Legacy; bug fixes only |
| `shmem` | always on | one node | Separate processes over shared memory |
| `local` | always on | one PE | Development |

UCX and libfabric are the two supported network backends. The repository's
[backend guide](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/docs/rofi-and-libfabric.md)
describes them in detail, with measured comparisons. Other backends (`ucx-basic`, `shmem-dist-emu`, and the
deprecated `libfabric-basic` / `libfabric-safe-basic`) exist for debugging and comparison.

## Key environment variables

Lamellar reads its settings from the environment; a value set on `LamellarWorldBuilder` takes precedence.
The full list, with defaults, is in the
[`env_var` module on docs.rs](https://docs.rs/lamellar/latest/lamellar/env_var/index.html) and the
[runtime guide](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/README.md#environment-variables).

| Variable | Meaning |
|---|---|
| `LAMELLAR_BACKEND` | Backend to use: `ucx`, `libfabric`, `rofi_c`, `shmem`, `local`, ... |
| `LAMELLAR_THREADS` | Threads per PE, counting the PE's main thread. With `1`, active messages run only while the main thread is in a blocking call |
| `LAMELLAR_HEAP_SIZE` | Size of the PE's symmetric heap for distributed allocations (`4G`, `512M`, ...) |
| `LAMELLAR_EXECUTOR` | Task executor: `lamellar` (default, work stealing) or `smol` |
| `LAMELLAR_LAUNCHER` | Launcher used by `#[lamellar::main]`: `prterun` (default) or `srun` |
| `LAMELLAR_PES`, `LAMELLAR_PES_PER_NODE` | PE counts for `#[lamellar::main]` (same as `--pes`, `--pes-per-node`) |
| `LAMELLAR_PANIC_ABORT` | A panic on any PE ends the whole job (default on; `0` turns it off) |

Tuning in brief: keep PEs x threads at or below the node's physical cores, and let Lamellar place its PEs (start
your launcher without CPU binding, or give each PE as many cores as it has threads). Lamellar warns at start-up
when it detects a binding that puts several PEs on the same cores.

## Launching jobs

There are two ways to start a multi-node job.

1. **Let the binary launch itself.** With `#[lamellar::main]` (on by default), a binary that is not already
   running under a launcher re-executes itself under `prterun` (or `srun` with `LAMELLAR_LAUNCHER=srun`).
   Launcher-agnostic options go after `--`:

   ```sh
   # inside an allocation from your cluster's scheduler
   ./my_app <app args> -- --nodes 2 --pes 8
   ```

2. **Use your cluster's launcher directly**, for example `srun` or `mpirun`. A process started this way is
   detected as already launched, and the backend bootstraps from the launcher's PMI (PMIx or PMI-2):

   ```sh
   srun --mpi=pmi2 --kill-on-bad-exit=1 -N 2 -n 8 ./my_app <app args>
   ```

   When you start the job yourself, make sure the launcher ends all PEs if one fails (for `srun`,
   `--kill-on-bad-exit=1`).

The self-launch machinery is the standalone
[`hpc_launch`](https://github.com/pnnl/lamellar/blob/master/process_management/hpc_launch/README.md) crate;
see the
[runtime guide](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/README.md#running-lamellar-applications)
for every launch flag and for the PMI that each launcher provides.
