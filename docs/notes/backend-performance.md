---
title: Backend performance
parent: Technical notes
nav_order: 3
---

# Backend performance
{: .no_toc }

1. TOC
{:toc}

---

## The two supported network backends

Lamellar's network communication goes through a *lamellae* (backend). Two are supported and comparable:

- **`ucx`** (feature `enable-ucx`) uses [UCX](https://openucx.org/) for one-sided puts, gets and atomics,
  several UCX workers per PE, and [UCC](https://github.com/openucx/ucc) for collectives. It is picked first when
  several backends are compiled in, and it is the recommended backend on InfiniBand.
- **`libfabric`** (feature `enable-libfabric`) uses [libfabric](https://ofiwg.github.io/libfabric/) for
  puts, gets and atomics, and either the provider's collectives or Lamellar's own (see below).

`rofi_c` is a legacy backend (bug fixes only). Both supported backends carry active messages over the same
command-queue design on top of one-sided operations, so most of the runtime above them is shared. Choose one at
build time with a Cargo feature and at run time with `LAMELLAR_BACKEND`; see
[Getting started](../getting-started.md#choosing-a-backend).

## How the numbers below were measured

Unless stated otherwise: 2 nodes with 64-core AMD EPYC CPUs and 100 Gb/s InfiniBand, usually 16 PEs x 4 threads
per node, with the runtime's own benchmark examples. Each change was measured as an A/B comparison against the
code just before it, with interleaved repeats (5 or 10 per side), and a difference counts only when the two
sides' ranges do not overlap. These are per-change results, not one end-to-end comparison with 0.9.1, so they
should not be multiplied together. Figures are rounded.

## What changed in 0.9.2

### libfabric collectives built on Lamellar put/get

libfabric's collective provider runs every all-gather as a ring of `P - 1` dependent steps, so its cost grew
linearly with the PE count. Memory region and array collectives on the `libfabric` backend now choose an
algorithm by operation, size and team size:

- small all-gathers (up to 4 KiB in all; 2 KiB on teams under 16 PEs; and up to 64 B per PE on teams of 16 PEs
  or more) run as one bitwise-OR all-reduce over the zero-padded result, `log2 P` rounds, with the same bits;
- every broadcast, all-reduces from 16 KiB per PE (not in-place ones), and larger all-gathers on teams of up to
  64 PEs (up to 128 PEs for up to 1 KiB per PE) run as the runtime's own algorithms built on Lamellar puts and
  gets. The all-reduce keeps the provider's recursive-doubling order, so floating-point results are the same
  bits;
- larger all-gathers on larger teams stay on the provider's ring. The put/get all-gather has every PE get from
  every other PE, and at 256 and 512 PEs (16 per node) it was up to 1.5x slower than the ring.

| Collective (2 nodes x 16 PEs) | Before | 0.9.2 |
|---|---|---|
| `gather_all`, 8 B | ~140 µs | ~33 µs |
| `broadcast` | ~150 µs | ~41 µs |
| `sum_all`, 32 KiB | ~630 µs | ~160 µs |
| `gather_all`, 32 KiB | ~2.4 ms | ~1.3 ms |

At 32 nodes x 16 PEs (512 PEs), `gather_all` 8 B goes from ~3.6 ms to ~0.3 ms and 64 B from ~3.6 ms to ~2.3 ms,
and `broadcast` from ~3.6 ms to ~0.3 ms; all-gathers of 128 B per PE and more take the same time as before.

`LAMELLAR_LIBFABRIC_COLL_MANUAL=none` restores the provider's algorithms; a list such as
`allgather,broadcast` forces the put/get algorithm for those collectives at every size. A blocking collective
on the put/get path does not also wait for this PE's earlier puts and gets (use `wait_all` as the fence).

### AtomicArray single-element operations

- **Result in the active-message reply.** A single `fetch_*`, `load`, `swap` or `compare_exchange` on
  one element of a built-in scalar type used to return its result through a one-sided memory region (an RDMA
  get, a release message, and a polling task on the owner). The result now comes back in the operation's
  active-message reply. A `fetch_add` to a PE on the other node went from about 79 to 36 µs on UCX and from
  about 119 to 42 µs on libfabric.
- **Direct on-node path.** On a native `AtomicArray` (integer element types), an operation on an element of this
  PE, or of a same-node PE whose memory the backend maps through on-node shared memory, now runs directly with the
  same CPU atomic the owning PE uses: about 0.5 µs instead of 55-67 µs. Coherence is unchanged (both paths use the
  owner's CPU atomics; no NIC atomics). `LAMELLAR_ATOMIC_ARRAY_DIRECT=off` turns the direct path off.
- Batch operations, generic (lock-based) atomic arrays and sub-team arrays are unchanged.

### Other changes

- **libfabric active-message latency grows only slightly with the PE count**: an 8 B single-target active message
  takes about 25 µs at 2 to 64 PEs on 2 nodes and about 32 µs at 512 PEs (before: about 29 µs at 2 PEs, 88 µs at
  64 PEs and 570 µs at 512 PEs).
- **Array reductions** (`sum` on an `AtomicArray`) were rewritten: roughly 0.04-0.06x of the earlier time.
- **Spawned `GlobalLockArray` operations**, with the FIFO lock queue: at 16 PEs, from about 85 ms to 0.4-0.7 ms
  per operation. Blocking lock-array operations cost 3-4 % more, the price of the fair queue.
- **Batched array operations** at 16 threads: 10-50 % faster.
- **libfabric `NetworkAtomicArray` `load`**: about 34 to 2 µs blocking.
- **UCX barriers**: 6-8 % faster.
- Known small costs: libfabric unmanaged network atomics are 2-5 % slower; checks of collective arguments add
  about 0.3 µs per network collective.

## Running the benchmarks

The benchmark programs are runtime examples in
[`lamellar-runtime/examples/bandwidths`](https://github.com/pnnl/lamellar/tree/master/lamellar-runtime/examples/bandwidths). Build them with the
backend's feature and start them with your cluster's launcher, for example:

```sh
cd lamellar-runtime
cargo build --release --features enable-ucx,enable-libfabric \
    --example rdma_op_latency --example coll_latency --example am_latency
# inside a two-node allocation; switch backends with LAMELLAR_BACKEND
LAMELLAR_BACKEND=ucx       ./target/release/examples/coll_latency -- --nodes 2 --pes-per-node 16 --threads-per-pe 4
LAMELLAR_BACKEND=libfabric ./target/release/examples/coll_latency -- --nodes 2 --pes-per-node 16 --threads-per-pe 4
```

`rdma_op_latency` times single puts, gets, atomics and barriers between two PEs; `coll_latency` times barrier,
`sum_all`, `gather_all` and (with `COLL_BCAST=1`) broadcast; `am_latency` times active messages. For a
fair A/B comparison, build both sides from the same source path and interleave their runs. The backends are
described in more detail in the
[backend guide](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/docs/rofi-and-libfabric.md), and each change is listed in the
[runtime CHANGELOG](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/CHANGELOG.md).
