---
title: Concepts
nav_order: 3
---

# The programming model
{: .no_toc }

This page is an overview. Each section links to the formal definitions on
[docs.rs](https://docs.rs/lamellar), which are the reference.
{: .fs-5 .fw-300 }

1. TOC
{:toc}

---

## PEs, worlds and teams

A **PE** (processing element) is one process of a Lamellar job, usually multi-threaded; it corresponds to an
MPI rank. The **world** is the set of all PEs, built with
[`LamellarWorldBuilder`](https://docs.rs/lamellar/latest/lamellar/struct.LamellarWorldBuilder.html) and represented by
[`LamellarWorld`](https://docs.rs/lamellar/latest/lamellar/struct.LamellarWorld.html). A **team**
([`LamellarTeam`](https://docs.rs/lamellar/latest/lamellar/struct.LamellarTeam.html)) is a subset of the world's PEs; distributed objects and
collective operations can be scoped to a team.

Two kinds of operation recur throughout the API:

- **Collective** operations must be called by every PE of the world or team that owns the object (barriers,
  constructing a distributed object). If a PE does not take part, the others wait.
- **One-sided** operations need only the calling PE (accessing local data, issuing a remote put or an active
  message).

## Asynchronous handles

Remote operations return a handle instead of a result. A handle can be `.await`ed inside async code,
`.spawn()`ed to run in the background, or `.block()`ed on from synchronous code. Each PE runs a task
executor (work stealing by default) whose threads execute local tasks and incoming active messages.

## Active messages

An **active message** (AM) is a Rust struct that is sent to a remote PE and executed there. Implement
`LamellarAM` for the struct and annotate the implementation with
[`#[lamellar::am]`](https://docs.rs/lamellar/latest/lamellar/active_messaging/attr.am.html); the macro generates the serialization and
registration code. AMs can return values and can launch further AMs. See the
[`active_messaging` module](https://docs.rs/lamellar/latest/lamellar/active_messaging/index.html).

## Darcs

A [**Darc**](https://docs.rs/lamellar/latest/lamellar/darc/struct.Darc.html) (distributed `Arc`) is a reference-counted pointer to an object that
exists on every PE of a team. It can be sent inside active messages, and it keeps the object alive until no PE
references it. `LocalRwDarc` and `GlobalRwDarc` add a per-PE or a global read/write lock for concurrent access. See the
[`darc` module](https://docs.rs/lamellar/latest/lamellar/darc/index.html).

## LamellarArrays

[**LamellarArrays**](https://docs.rs/lamellar/latest/lamellar/array/index.html) are distributed arrays whose elements are spread over the PEs with a
block or cyclic distribution. The array types differ in the access guarantees they give:

| Type | Access |
|---|---|
| [`UnsafeArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.UnsafeArray.html) | No synchronization; the caller is responsible |
| [`ReadOnlyArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.ReadOnlyArray.html) | Read only, no locking needed |
| [`AtomicArray`](https://docs.rs/lamellar/latest/lamellar/array/enum.AtomicArray.html) | Element-wise atomic operations |
| [`LocalLockArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.LocalLockArray.html) / [`GlobalLockArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.GlobalLockArray.html) | Access guarded by a per-PE or a global lock |
| [`NetworkAtomicArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.NetworkAtomicArray.html) | Atomics applied by the network device where the backend supports it |

Arrays support element-wise and batched operations (`load`, `store`, `add`, `compare_exchange`, ...),
distributed and one-sided [iterators](https://docs.rs/lamellar/latest/lamellar/array/iterator/index.html) for data-parallel work, and conversion
between types.

## Atomics

Atomic updates are available on single elements and in batches through `AtomicArray` and
`NetworkAtomicArray`. A batched operation packs its indices and values into one message per destination PE, which matters for
fine-grained, irregular access patterns.

## Collectives

Arrays offer two kinds of reduction. The array-wide reductions such as `sum`, `prod`, `min` and `max`
are one-sided: any single PE can call them and get the result for the whole array.

Besides `barrier`, arrays also provide team collectives that work on a range of each PE's local segment:
reductions (`sum_all`, `prod_all`, `sum_at_pe`, ...) and data movement (`broadcast_from_pe`,
`gather_all`, `gather_at_pe`, `scatter_from_pe` and `alltoall`). These must be called by all PEs of the
owning team, in the same order and with compatible ranges. They are `unsafe` because the caller must
keep conflicting accesses away from those elements until the operation completes; see the Safety
sections on [docs.rs](https://docs.rs/lamellar/latest/lamellar/array/index.html).

## Memory regions

For direct control, [memory regions](https://docs.rs/lamellar/latest/lamellar/memregion/index.html) expose memory that other PEs can read and write
with one-sided `put` and `get`. This interface is `unsafe`: prefer LamellarArrays unless you need it.

## Further reading

- [Runtime guide](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/README.md) in the repository
- [Examples](https://github.com/pnnl/lamellar/tree/master/lamellar-runtime/examples)
- [Tutorials](tutorials/index.md)
