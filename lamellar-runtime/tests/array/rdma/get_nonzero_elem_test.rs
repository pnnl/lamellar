//! BE-COLL4: the network backends (libfabric, libfabric-basic, libfabric-safe-basic, UCX, UCX-basic, rofi_c) used to
//! fill get destinations with `std::mem::zeroed::<T>()`, which is undefined behaviour for an element type whose all-zero
//! bytes are not a value (here a struct holding a `NonZeroU32`); in a debug build the old code aborted on the first
//! get. This harness runs every get form on such a type, from every PE to every PE: array `get` / `blocking_get` /
//! `get_buffer` / `blocking_get_buffer` / the `_pe` forms (handle `block`, `spawn` and `await`), and region `get` /
//! `get_buffer`. The changed code only runs on the network backends, so run it there with 2 or more PEs, e.g.
//! `cargo run --example get_nonzero_elem_test --features enable-ucx -- [elems per PE] -- --pes 2 --lamellae ucx`.
//! A small and a large element count exercise both the direct and the staged get paths.

use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;
use std::num::NonZeroU32;

#[lamellar::AmData(Debug, ArrayOps, PartialEq)]
struct Tagged {
    tag: NonZeroU32,
    val: u32,
}

impl Default for Tagged {
    fn default() -> Self {
        Tagged {
            tag: NonZeroU32::MIN,
            val: 0,
        }
    }
}

fn elem(pe: usize, i: usize) -> Tagged {
    Tagged {
        tag: NonZeroU32::new((1000 + pe * 100_000 + i) as u32).unwrap(),
        val: (pe * 100_000 + i) as u32,
    }
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let k: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(4096);
    assert!(k >= 3, "need at least 3 elements per PE");
    let world = LamellarWorldBuilder::new().build();
    let (me, n) = (world.my_pe(), world.num_pes());

    let array = GlobalLockArray::<Tagged>::new(&world, n * k, Distribution::Block).block();
    {
        let mut local = array.write_local_data().block();
        for (i, e) in local.iter_mut().enumerate() {
            *e = elem(me, i);
        }
    }
    let region: SharedMemoryRegion<Tagged> = world.alloc_shared_mem_region(k).block();
    // SAFETY: no other PE accesses this PE's part of the region until the barrier below.
    unsafe {
        for (i, e) in region.as_mut_slice().iter_mut().enumerate() {
            *e = elem(me, i);
        }
    }
    world.barrier();

    let all: Vec<Tagged> = (0..n)
        .flat_map(|p| (0..k).map(move |i| elem(p, i)))
        .collect();
    for p in 0..n {
        let (first, last) = (p * k, p * k + k - 1);
        let chunk = &all[first..first + k];
        assert_eq!(
            array.blocking_get(first),
            elem(p, 0),
            "blocking_get from PE {p}"
        );
        assert_eq!(
            array.get(last).block(),
            elem(p, k - 1),
            "get.block from PE {p}"
        );
        assert_eq!(
            world.block_on(array.get(last)),
            elem(p, k - 1),
            "get.await from PE {p}"
        );
        assert_eq!(
            array.get(first).spawn().block(),
            elem(p, 0),
            "get.spawn from PE {p}"
        );
        assert_eq!(
            array.blocking_get_buffer(first, k),
            chunk,
            "blocking_get_buffer from PE {p}"
        );
        assert_eq!(
            array.get_buffer(first, k).block(),
            chunk,
            "get_buffer.block from PE {p}"
        );
        assert_eq!(
            world.block_on(array.get_buffer(first, k)),
            chunk,
            "get_buffer.await from PE {p}"
        );
        assert_eq!(
            array.get_buffer(first, 3).spawn().block(),
            &chunk[..3],
            "get_buffer.spawn from PE {p}"
        );
        assert_eq!(
            array.blocking_get_pe(p, 1),
            elem(p, 1),
            "blocking_get_pe from PE {p}"
        );
        assert_eq!(array.get_pe(p, 2).block(), elem(p, 2), "get_pe from PE {p}");
        assert_eq!(
            array.blocking_get_buffer_pe(p, 0, k),
            chunk,
            "blocking_get_buffer_pe from PE {p}"
        );
        // SAFETY: every PE only reads the region after the barrier above, and nothing writes it until the end.
        unsafe {
            assert_eq!(
                region.get(p, 2).block(),
                elem(p, 2),
                "region get from PE {p}"
            );
            assert_eq!(
                world.block_on(region.get(p, 2)),
                elem(p, 2),
                "region get.await from PE {p}"
            );
            assert_eq!(
                region.get_buffer(p, 0, k).block(),
                chunk,
                "region get_buffer from PE {p}"
            );
            assert_eq!(
                region.get_buffer(p, 1, 2).spawn().block(),
                &chunk[1..3],
                "region get_buffer.spawn from PE {p}"
            );
        }
    }
    // One buffer get across every PE's block.
    assert_eq!(
        array.blocking_get_buffer(0, n * k),
        all,
        "whole-array blocking_get_buffer"
    );
    world.barrier();
    println!("PE{me}: get_nonzero_elem_test PASS ({k} elements per PE, {n} PEs)");
}
