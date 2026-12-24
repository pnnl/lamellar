---
title: Lamellar in one sitting
parent: Tutorials
nav_order: 2
---

# Lamellar in one sitting
{: .no_toc }

Based on the April 2025 tutorial by Ryan D. Friese (PNNL); updated for Lamellar 0.9.2.
{: .fs-5 .fw-300 }

A tour of Lamellar's programming model: PEs, active messages, handles, Darcs, LamellarArrays and their
iterators. It assumes the Rust covered in [Rust for HPC programmers](rust-primer.md). The
[Concepts](../concepts.md) page is the short reference to the same ideas, and
[docs.rs](https://docs.rs/lamellar/latest/lamellar/) has the full API.

Every program on this page compiles against Lamellar 0.9.2 and was run with one and with two PEs. To try
one, put it in `src/main.rs` of a crate that depends on `lamellar` (see [Getting started](../getting-started.md)),
then run it with two PEs on one machine over the shared-memory backend:

```sh
cargo build --release
./target/release/my_app -- --pes 2 --lamellae shmem
```

The outputs shown are from such runs. Lines printed by different PEs can come out in any order.

1. TOC
{:toc}

---

## The stack and its names

Lamellar is an asynchronous tasking and PGAS (partitioned global address space) runtime for HPC, written in
Rust. From the top down:

| Layer | What it provides |
|---|---|
| Your application | Runs on every PE |
| [LamellarArrays](https://docs.rs/lamellar/latest/lamellar/array/index.html) | Distributed arrays: a higher-level data structure, built on Darcs |
| [Darcs](https://docs.rs/lamellar/latest/lamellar/darc/index.html) | Distributed `Arc`s: reference-counted objects with a copy on every PE |
| [Active messages](https://docs.rs/lamellar/latest/lamellar/active_messaging/index.html) | Distributed asynchronous tasks |
| Thread pool | Each PE's executor, which runs active messages and futures |
| Lamellae | The interface to the network: `ucx` and `libfabric` across nodes, `shmem` and `local` on one node (see [Choosing a backend](../getting-started.md#choosing-a-backend)) |

A **PE** (processing element) is one process of a Lamellar job, the equivalent of an MPI rank. A PE runs
several OS threads, and a node can run several PEs, for example one per socket. The **world**
([`LamellarWorld`](https://docs.rs/lamellar/latest/lamellar/struct.LamellarWorld.html), built by
[`LamellarWorldBuilder`](https://docs.rs/lamellar/latest/lamellar/struct.LamellarWorldBuilder.html)) is the set of
all PEs; a **team** ([`LamellarTeam`](https://docs.rs/lamellar/latest/lamellar/struct.LamellarTeam.html)) is a
subset of them. See [PEs, worlds and teams](../concepts.md#pes-worlds-and-teams).

## Active messages

An **active message** (AM) is data plus processing instructions: a struct that is sent to a PE, and code that
runs there with the struct as input. Two attribute macros generate the serialization and registration code:

- [`#[AmData]`](https://docs.rs/lamellar/latest/lamellar/active_messaging/attr.AmData.html) goes on the struct
  (the AM's input data), in place of `#[derive(...)]`, and takes the same list of traits to derive.
- [`#[am]`](https://docs.rs/lamellar/latest/lamellar/active_messaging/attr.am.html) goes on the struct's
  implementation of [`LamellarAM`](https://docs.rs/lamellar/latest/lamellar/active_messaging/trait.LamellarAM.html),
  whose `async fn exec(self)` is the task. `exec` can return data to the PE that sent the AM.

An AM can go to one PE (`exec_am_pe`), to every PE (`exec_am_all`), or run on the calling PE
(`exec_am_local`); these are methods of the
[`ActiveMessaging`](https://docs.rs/lamellar/latest/lamellar/active_messaging/trait.ActiveMessaging.html) trait,
implemented by the world and by teams. Each PE here sends one AM to the next PE:

```rust
use lamellar::active_messaging::prelude::*;

#[AmData(Debug, Clone)] // replaces #[derive(...)]; the AM's input data
struct HelloWorldAm {
    msg: String,
    orig_pe: usize,
}

#[am] // the processing instructions, run on the destination PE
impl LamellarAM for HelloWorldAm {
    async fn exec(self) {
        println!("PE {} received {:?}", lamellar::current_pe, self);
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let pe = (world.my_pe() + 1) % world.num_pes(); // the next PE, wrapping around
    world
        .exec_am_pe(
            pe,
            HelloWorldAm {
                msg: "Hello World".to_string(),
                orig_pe: world.my_pe(),
            },
        )
        .block();
}
```

With two PEs (the two lines can come in either order):

```text
PE 0 received HelloWorldAm { msg: "Hello World", orig_pe: 1 }
PE 1 received HelloWorldAm { msg: "Hello World", orig_pe: 0 }
```

Inside `exec`, `lamellar::current_pe`, `lamellar::num_pes`, `lamellar::world` and `lamellar::team` give
the executing PE's context. See [Active messages](../concepts.md#active-messages).

## Handles: `block`, `spawn` and `.await`

Remote operations in Lamellar are asynchronous: they return a **handle** instead of a result. A handle can be
used in three ways:

- `.block()` waits for the result on the calling thread, from ordinary (non-async) code;
- `.spawn()` starts the operation in the background and returns a new handle for its result
  ([`LamellarTask`](https://docs.rs/lamellar/latest/lamellar/struct.LamellarTask.html)), so the thread is free to do
  other work;
- every handle is a future, so inside async code you can `.await` it, and other tasks run while it waits.

Rust futures are lazy, and so are the handles of `exec_am_*`: nothing is sent until the handle is blocked on,
spawned or awaited. (The `spawn_am_pe` / `spawn_am_all` methods send at once, and return a handle you can still block on or
await.)
The compiler warns about a handle that is never used.

```rust
use lamellar::active_messaging::prelude::*;

#[AmData(Debug, Clone)]
struct Square {
    x: usize,
}

#[am]
impl LamellarAM for Square {
    async fn exec(self) -> usize {
        self.x * self.x
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let pe = (world.my_pe() + 1) % world.num_pes();

    // option 1: block this thread until the result arrives
    let a = world.exec_am_pe(pe, Square { x: 3 }).block();

    // option 2: start the operation now, keep a handle to its result
    let handle = world.exec_am_pe(pe, Square { x: 4 }).spawn();
    // ... the thread is free to do other work here ...
    let b = handle.block();

    // option 3: every handle is a future; .await it inside async code
    let c = world.block_on(async { world.exec_am_pe(pe, Square { x: 5 }).await });

    assert_eq!((a, b, c), (9, 16, 25));
    println!("PE {}: {a} {b} {c}", world.my_pe());
}
```

```text
PE 0: 9 16 25
PE 1: 9 16 25
```

The handle types are listed on docs.rs, for example
[`AmHandle`](https://docs.rs/lamellar/latest/lamellar/active_messaging/struct.AmHandle.html). See
[Asynchronous handles](../concepts.md#asynchronous-handles).

## Darcs

A [`Darc<T>`](https://docs.rs/lamellar/latest/lamellar/darc/struct.Darc.html) (distributed atomically
reference-counted pointer) is an `Arc` for distributed memory:

- Each PE of the world or team it is created on holds its own instance of the inner object. Creating one is a
  collective operation.
- It has a global lifetime: the object stays valid, on every PE, while any PE still holds a reference. The
  `#[AmData]` macro adds the (de)serialization that keeps the reference counts right when a Darc is sent inside an
  active message.
- Like `Arc`, it gives no mutable access to the inner object. Use atomics or locks inside it, or
  [`LocalRwDarc`](https://docs.rs/lamellar/latest/lamellar/darc/struct.LocalRwDarc.html) and
  [`GlobalRwDarc`](https://docs.rs/lamellar/latest/lamellar/darc/struct.GlobalRwDarc.html), which add a per-PE or a
  global read/write lock.

Darcs are meant to be used in active messages, so that AMs can reach and change shared Rust objects on any PE:

```rust
use lamellar::active_messaging::prelude::*;
use lamellar::darc::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[AmData(Clone)]
struct DarcAm {
    darc: Darc<AtomicUsize>, // each PE holds its own AtomicUsize
}

#[am]
impl LamellarAM for DarcAm {
    async fn exec(self) {
        self.darc.fetch_add(1, Ordering::Relaxed); // updates the copy on the executing PE
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let num_pes = world.num_pes();
    // collective: every PE of the world (or of a team) takes part
    let darc = Darc::new(&world, AtomicUsize::new(0))
        .block()
        .expect("PE is a member of the team");
    let am = DarcAm { darc: darc.clone() };
    for i in 0..1000 {
        let _ = world.exec_am_pe(i % num_pes, am.clone()).spawn();
    }
    world.wait_all(); // wait for this PE's AMs to finish
    world.barrier(); // and for every other PE's
    println!("PE {}: {}", world.my_pe(), darc.load(Ordering::Relaxed));
}
```

Each PE sends 1000 AMs, spread evenly over the PEs, so with two PEs each PE's counter ends at 1000 (500 AMs from
itself, 500 from the other PE):

```text
PE 0: 1000
PE 1: 1000
```

`Darc::new` returns an error on a PE that is not a member of the team; on the world it always succeeds. See
[Darcs](../concepts.md#darcs).

## LamellarArrays

A [LamellarArray](https://docs.rs/lamellar/latest/lamellar/array/index.html) is a distributed array, spread over
the PEs of a world or team with a [`Distribution`](https://docs.rs/lamellar/latest/lamellar/array/enum.Distribution.html)
of `Block` or `Cyclic`. The array types differ in how they protect concurrent access:

| Type | Protection | Notes |
|---|---|---|
| [`ReadOnlyArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.ReadOnlyArray.html) | Not needed | No writes |
| [`AtomicArray`](https://docs.rs/lamellar/latest/lamellar/array/enum.AtomicArray.html) | Per element | [`NativeAtomicArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.NativeAtomicArray.html) (CPU atomics) for types that have them, else [`GenericAtomicArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.GenericAtomicArray.html) (a lock per element) |
| [`NetworkAtomicArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.NetworkAtomicArray.html) | Per element | Atomics applied by the network device where the backend supports it |
| [`LocalLockArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.LocalLockArray.html) | Per PE | A read/write lock on each PE's part of the array |
| [`GlobalLockArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.GlobalLockArray.html) | Whole array | One read/write lock across all PEs |
| [`UnsafeArray`](https://docs.rs/lamellar/latest/lamellar/array/struct.UnsafeArray.html) | None | Most methods are `unsafe`; the caller is responsible |

All of them:

- support global indexing (across the whole array) and local indexing (this PE's part);
- have [iterators](#iteration) in the style of Rust's own, and sub-arrays;
- give no guarantee about the order in which operations on different indices complete;
- are built on Darcs, and convert from one type to another at run time with the `into_*` methods. A
  conversion is collective, and waits until each PE holds a single reference to the array, so two array types
  never reference the same memory at once.

```rust
use lamellar::array::prelude::*;

const ARRAY_LEN: usize = 1000;

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    // collective; ARRAY_LEN is the global length; also Distribution::Cyclic
    let ll_array = LocalLockArray::<usize>::new(&world, ARRAY_LEN, Distribution::Block).block();
    ll_array
        .dist_iter_mut() // mutable data-parallel iteration; the array type keeps it safe
        .enumerate()
        .filter(|(i, _)| i % 2 == 0)
        .for_each(move |(i, e)| *e = i * (my_pe + 1))
        .block();

    // collective; waits until each PE holds a single reference to the array
    let ro_array = ll_array.into_read_only().block();
    let idx = vec![1, 100, 632, 854];
    let vals_handle = ro_array.batch_load(idx.clone()).spawn();
    // ... do other work ...
    let vals = vals_handle.block();

    let atomic_array = ro_array.into_atomic().block();
    let _ = atomic_array.add(idx[1], vals[1]).block();
    atomic_array.barrier();
    let sum = atomic_array.sum().block();
    println!("PE {my_pe}: vals {vals:?} sum {sum:?}");
}
```

With two PEs:

```text
PE 0: vals [0, 100, 1264, 1708] sum Some(436950)
PE 1: vals [0, 100, 1264, 1708] sum Some(436950)
```

Each PE sets the even-indexed elements of its own part of the array to `index * (my_pe + 1)`, and the batched
load then reads four elements wherever they live (odd indices stay 0). Both PEs add 100 to element 100 before the
sum. The reductions (`sum`, `prod`, `max`, `min`) return an `Option`,
which is `None` for an empty array. On an `AtomicArray` they are one-sided: the calling PE collects the result,
and other PEs may still be updating elements meanwhile, so convert to a `ReadOnlyArray` first when you need a
consistent snapshot. See [LamellarArrays](../concepts.md#lamellararrays).

## Element-wise operations

Operations on single elements are grouped into traits, by what they need from the element type `T`. Each one
returns a handle: [`ArrayOpHandle`](https://docs.rs/lamellar/latest/lamellar/array/struct.ArrayOpHandle.html)
for an operation with no result, a fetch handle that yields the old value for `load`, `swap` and the `fetch_*`
operations, and a handle that yields a `Result` for the compare-exchange operations. Which traits an array implements depends on its type: a `ReadOnlyArray` only loads, an `AtomicArray`
has all of them, and on an `UnsafeArray` they are `unsafe`.

| Trait | `T` must be | Methods |
|---|---|---|
| [`AccessOps`](https://docs.rs/lamellar/latest/lamellar/array/trait.AccessOps.html) | `Dist` | `store(i, val)`, `swap(i, val)` |
| [`ReadOnlyOps`](https://docs.rs/lamellar/latest/lamellar/array/trait.ReadOnlyOps.html) | `Dist` | `load(i)` |
| [`ArithmeticOps`](https://docs.rs/lamellar/latest/lamellar/array/trait.ArithmeticOps.html) | `Dist` + `AddAssign`, `SubAssign`, `MulAssign`, `DivAssign`, `RemAssign` | `add`, `sub`, `mul`, `div`, `rem`, and `fetch_add` ... `fetch_rem` |
| [`BitWiseOps`](https://docs.rs/lamellar/latest/lamellar/array/trait.BitWiseOps.html) | `Dist` + `BitAndAssign`, `BitOrAssign`, `BitXorAssign` | `bit_and`, `bit_or`, `bit_xor`, and `fetch_bit_and` ... `fetch_bit_xor` |
| [`ShiftOps`](https://docs.rs/lamellar/latest/lamellar/array/trait.ShiftOps.html) | `Dist` + `ShlAssign`, `ShrAssign` | `shl`, `shr`, `fetch_shl`, `fetch_shr` |
| [`MinMaxOps`](https://docs.rs/lamellar/latest/lamellar/array/trait.MinMaxOps.html) | `Dist` + `PartialOrd` | `min`, `max`, `fetch_min`, `fetch_max` |
| [`CompareExchangeOps`](https://docs.rs/lamellar/latest/lamellar/array/trait.CompareExchangeOps.html) | `Dist` + `Eq` | `compare_exchange(i, current, new)` |
| [`CompareExchangeEpsilonOps`](https://docs.rs/lamellar/latest/lamellar/array/trait.CompareExchangeEpsilonOps.html) | `Dist` + `PartialEq` + `PartialOrd` + `Sub` | `compare_exchange_epsilon(i, current, new, eps)` |

[`Dist`](https://docs.rs/lamellar/latest/lamellar/memregion/trait.Dist.html) is the trait for types that can be
elements of a distributed array: `Copy + Send + Sync + 'static` and serializable. The primitive numeric types
implement it and the operation traits. For your own element type, list the operations to derive in
`#[AmData(ArrayOps(...), ...)]`; see
[`ArrayOps`](https://docs.rs/lamellar/latest/lamellar/array/derive.ArrayOps.html).

```rust
use lamellar::array::prelude::*;

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let array = AtomicArray::<usize>::new(&world, 16, Distribution::Block).block();
    if world.my_pe() == 0 {
        let _ = array.store(3, 10).block(); // AccessOps
        let old = array.swap(3, 20).block(); // AccessOps: returns the old value
        let cur = array.load(3).block(); // ReadOnlyOps
        let _ = array.add(4, 5).block(); // ArithmeticOps
        let prev = array.fetch_mul(4, 3).block(); // ArithmeticOps, fetching form
        let _ = array.bit_or(5, 0b0110).block(); // BitWiseOps
        let prev_bits = array.fetch_shl(5, 1).block(); // ShiftOps
        let _ = array.fetch_max(6, 7).block(); // MinMaxOps (array.max() with no arguments is the reduction)
        let swapped = array.compare_exchange(6, 7, 8).block(); // CompareExchangeOps: Result<T, T>
        let failed = array.compare_exchange(6, 7, 9).block();
        println!("old {old} cur {cur} prev {prev} prev_bits {prev_bits:#b}");
        println!("swapped {swapped:?} failed {failed:?}");
        assert_eq!((old, cur, prev, prev_bits), (10, 20, 5, 0b0110));
        assert_eq!((swapped, failed), (Ok(7), Err(8)));
        assert_eq!(array.load(4).block(), 15);
        assert_eq!(array.load(5).block(), 0b1100);
    }
    world.barrier();

    // floating point: compare_exchange_epsilon (CompareExchangeEpsilonOps)
    let f = AtomicArray::<f64>::new(&world, 16, Distribution::Block).block();
    if world.my_pe() == 0 {
        let _ = f.store(0, 1.0).block();
        let r = f.compare_exchange_epsilon(0, 1.0 + 1e-12, 2.0, 1e-9).block();
        println!("epsilon {r:?}");
        assert_eq!(r, Ok(1.0));
    }
    world.barrier();
}
```

The assertions hold with any number of PEs:

```text
old 10 cur 20 prev 5 prev_bits 0b110
swapped Ok(7) failed Err(8)
epsilon Ok(1.0)
```

On an `AtomicArray`, `max()` and `min()` with no arguments are the array reductions, and take precedence over
the element-wise `MinMaxOps::max(i, val)`; call the latter as `MinMaxOps::max(&array, i, val)`, or use
`fetch_max`, as here.

## Batched operations

Every element-wise operation also has a batched form, `batch_<op>`, which takes a list of indices, a list of
values, or both, and returns a batch handle (for example
[`ArrayBatchOpHandle`](https://docs.rs/lamellar/latest/lamellar/array/struct.ArrayBatchOpHandle.html)). The
runtime groups the requests by destination PE and sends one message to each, which is what makes many small,
irregular updates fast. A batched operation is launched when it is called, even if its handle is never awaited;
the handle only reports completion.

The lists can be any [`OpInput`](https://docs.rs/lamellar/latest/lamellar/array/trait.OpInput.html): a single
value, a `Vec<T>`, `&Vec<T>`, `&[T]`, or the local data of an array. There are three batching forms:

- **many indices, one value:** `a.batch_add(indices, 2)` adds 2 to each listed element;
- **many indices, many values:** `a.batch_add(indices, vals)` pairs them one to one;
- **one index, many values:** `a.batch_add(index, vals)` adds every value to the same element.

One index with one value is the ordinary, non-batched `a.add(index, val)`.

```rust
use lamellar::array::prelude::*;

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let a = AtomicArray::<usize>::new(&world, 8, Distribution::Block).block();
    if world.my_pe() == 0 {
        // one index, one value (the non-batched form)
        let _ = a.add(1, 1).block();
        // many indices, one value: add 2 to each listed element
        a.batch_add(vec![2, 6, 1, 3], 2).block();
        // many indices, many values: paired one-to-one
        a.batch_add(vec![0, 5, 7], vec![9, 4, 6]).block();
        // one index, many values: add every value to the same element
        a.batch_add(4, vec![1, 2, 3]).block();
    }
    a.barrier();
    if world.my_pe() == 0 {
        let v: Vec<usize> = a.onesided_iter().into_iter().collect();
        println!("{v:?}");
        assert_eq!(v, vec![9, 3, 2, 2, 6, 4, 2, 6]);
        // batched fetching op: one result per index
        let old = a.batch_fetch_add(vec![0, 1], 10).block();
        println!("{old:?}");
        assert_eq!(old, vec![9, 3]);
    }
    a.barrier();
}
```

```text
[9, 3, 2, 2, 6, 4, 2, 6]
[9, 3]
```

Starting from zeros, element 1 gets `+1` and then `+2`, elements 2, 3 and 6 get `+2`, elements 0, 5 and 7 get
`+9`, `+4` and `+6`, and element 4 gets `+1 +2 +3`. The operations run only on PE 0 here, so the result does not
depend on the number of PEs.

## Iteration

LamellarArrays aim for Rust-like interfaces, and provide three kinds of iterator. All of them keep the
guarantees of the array type: a mutable iterator over a `LocalLockArray` takes the lock, and one over an
`AtomicArray` yields atomic elements with `load` and `store`.

| Iterator | Created with | Data parallel | Moves data | Runs on |
|---|---|---|---|---|
| [Distributed](https://docs.rs/lamellar/latest/lamellar/array/iterator/distributed_iterator/trait.DistributedIterator.html) | `dist_iter()`, `dist_iter_mut()` | Yes | Maybe (for some adapters and consumers) | All PEs (collective) |
| [Local](https://docs.rs/lamellar/latest/lamellar/array/iterator/local_iterator/trait.LocalIterator.html) | `local_iter()`, `local_iter_mut()` | Yes | No | Each PE, over its own data |
| [One-sided](https://docs.rs/lamellar/latest/lamellar/array/iterator/one_sided_iterator/trait.OneSidedIterator.html) | `onesided_iter()` | No (serial) | Yes | The calling PE only |

Distributed and local iterators run on the PE's thread pool. One-sided iterators read only, and turn into a
standard Rust iterator with `into_iter()` (or a stream with `into_stream()`), so every standard adapter and
consumer works on them. See the
[`iterator` module](https://docs.rs/lamellar/latest/lamellar/array/iterator/index.html).

Iterator methods are either **adapters**, which return a new iterator, or **consumers**, which run the
iteration and return a handle. As with Rust iterators, nothing happens until an iterator is consumed (and its
handle blocked on, spawned or awaited).

| | Distributed | Local |
|---|---|---|
| Adapters | `filter`, `filter_map`, `map`, `monotonic` | `filter`, `filter_map`, `map`, `monotonic` |
| Indexed adapters | `enumerate`, `skip`, `step_by`, `take` | `enumerate`, `chunks`, `skip`, `step_by`, `take`, `zip` |
| Consumers | `for_each`, `for_each_async`, `reduce`, `collect`, `collect_async`, `count`, `sum` | the same |

`enumerate` on a distributed iterator counts global indices; on a local iterator it counts this PE's elements.
`monotonic` yields increasing, unique indices that have no relation to where the data is. A distributed
consumer is collective, and its result (a `sum`, `count` or new array from `collect`) covers the whole array;
a local consumer covers this PE's part.

Each consumer also has a `_with_schedule` form, which chooses how the PE's threads share the work, like the
schedules of an OpenMP `for` loop:

```rust
pub enum Schedule {
    Static,       // the elements divided evenly among the threads
    Dynamic,      // one element at a time per thread
    Chunk(usize), // several elements at a time per thread
    Guided,       // chunks that get smaller as the iteration goes on
    WorkStealing, // Static to start, then idle threads steal work
}
```

(This is [`Schedule`](https://docs.rs/lamellar/latest/lamellar/array/iterator/enum.Schedule.html), shown without
its attributes.) The plain consumers use `Static`.

```rust
use lamellar::array::prelude::*;

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let array = AtomicArray::<usize>::new(&world, 100, Distribution::Block).block();
    array
        .dist_iter_mut()
        .enumerate()
        .for_each_with_schedule(Schedule::WorkStealing, |(i, e)| e.store(i))
        .block();
    let array = array.into_read_only().block();

    // distributed consumers: collective, the result covers the whole array
    let total = array.dist_iter().map(|e| *e).sum().block();
    let evens = array
        .dist_iter()
        .filter(|e| **e % 2 == 0)
        .count_with_schedule(Schedule::Dynamic)
        .block();
    let small = array
        .dist_iter()
        .map(|e| *e)
        .filter(|e| *e < 10)
        .collect::<AtomicArray<usize>>(Distribution::Block)
        .block();

    // local consumers: only this PE's elements
    let local_max = array
        .local_iter()
        .map(|e| *e)
        .reduce_with_schedule(Schedule::Guided, |a, b| a.max(b))
        .block();

    // one-sided: a plain Rust iterator over the whole array, on the calling PE only
    let first_five: Vec<usize> = array.onesided_iter().into_iter().take(5).collect();

    println!("PE {my_pe}: total {total} evens {evens} small.len {} local_max {local_max:?} first {first_five:?}", small.len());
    assert_eq!(total, 4950);
    assert_eq!(evens, 50);
    assert_eq!(small.len(), 10);
}
```

With two PEs:

```text
PE 0: total 4950 evens 50 small.len 10 local_max Some(49) first [0, 1, 2, 3, 4]
PE 1: total 4950 evens 50 small.len 10 local_max Some(99) first [0, 1, 2, 3, 4]
```

## Comparing the three iterators

Each kind of iterator, enumerated over the same four-element array on two PEs:

```rust
use lamellar::array::prelude::*;

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let array = AtomicArray::<usize>::new(&world, 4, Distribution::Block).block();
    // initialize the array to [0, 1, 2, 3]
    array.dist_iter_mut().enumerate().for_each(|(i, e)| e.store(i)).block();
    array.barrier();

    array
        .dist_iter()
        .enumerate()
        .for_each(move |(i, e)| println!("dist     PE: {my_pe} i: {i} e: {}", e.load()))
        .block();
    array.barrier();
    array
        .local_iter()
        .enumerate()
        .for_each(move |(i, e)| println!("local    PE: {my_pe} i: {i} e: {}", e.load()))
        .block();
    array.barrier();
    array
        .onesided_iter()
        .into_iter()
        .enumerate()
        .for_each(move |(i, e)| println!("onesided PE: {my_pe} i: {i} e: {e}"));
}
```

The output, grouped by iterator and PE:

```text
dist     PE: 0 i: 0 e: 0
dist     PE: 0 i: 1 e: 1
dist     PE: 1 i: 2 e: 2
dist     PE: 1 i: 3 e: 3
local    PE: 0 i: 0 e: 0
local    PE: 0 i: 1 e: 1
local    PE: 1 i: 0 e: 2
local    PE: 1 i: 1 e: 3
onesided PE: 0 i: 0 e: 0
onesided PE: 0 i: 1 e: 1
onesided PE: 0 i: 2 e: 2
onesided PE: 0 i: 3 e: 3
onesided PE: 1 i: 0 e: 0
onesided PE: 1 i: 1 e: 1
onesided PE: 1 i: 2 e: 2
onesided PE: 1 i: 3 e: 3
```

- **Distributed:** the enumeration spans the PEs. PE 0 iterates over global indices 0 and 1, and PE 1 over 2
  and 3.
- **Local:** the enumeration counts only local data, so both PEs count from 0.
- **One-sided:** each PE independently iterates over the entire array, fetching the remote part.

The order of the lines is not fixed. The PEs print concurrently, and within a PE the threads of a distributed or
local iterator process elements in any order (the two PE 0 `dist` lines can come out either way round). In five
runs, the set of lines was always the one above, and their order varied.

## Performance

The April 2025 tutorial closed with two irregular-access benchmarks: a histogram (random increments of a
distributed array) and an index gather (random reads from one). In Lamellar each is a single batched call,
`batch_add` on an `AtomicArray` or `batch_load` on a `ReadOnlyArray`, where hand-written aggregation of active
messages takes about ten times as many lines of code. The [SC24 workshop paper](../papers/index.md#papers)
describes Lamellar's design and its performance. A small histogram is in the runtime examples:
[`histo.rs`](https://github.com/pnnl/lamellar/blob/master/lamellar-runtime/examples/array_examples/histo.rs).

## Next steps

- Lamellar's code is open source (BSD license) at [github.com/pnnl/lamellar](https://github.com/pnnl/lamellar);
  the runtime is published on [crates.io](https://crates.io/crates/lamellar), and its documentation on
  [docs.rs](https://docs.rs/lamellar/latest/lamellar/) has hundreds of runnable examples.
- The hands-on [tutorials](index.md) have exercises with solutions.
- The [runtime examples](https://github.com/pnnl/lamellar/tree/master/lamellar-runtime/examples) cover each
  feature in a small program.
