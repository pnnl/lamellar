//! Correctness-only coverage for collective transfers above RxM's eager limit.
//! Run with different FI_OFI_RXM_BUFFER_SIZE / SAR_LIMIT / USE_RNDV_WRITE settings.
//! Compact output avoids mixing multi-megabyte result vectors from different PEs.
use lamellar::memregion::prelude::*;
use lamellar::{BroadcastInput, LamellarBuffer};

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let rank = world.my_pe();
    let size = world.num_pes();
    let root = 1 % size;
    let len = 4096usize; // 32 KiB per contribution; gather output is 128 KiB at 4 PEs.
    let expected = |i: usize, pe: usize, round: usize| (pe * 10000 + i + round) as u64;

    for round in 0..3 {
        let region = world.alloc_shared_mem_region::<u64>(len).block();
        unsafe {
            for (i, value) in region.as_mut_slice().iter_mut().enumerate() {
                *value = expected(i, rank, round);
            }
        }
        world.barrier();
        let sum = unsafe { region.sum_all(0, len).block() };
        assert_eq!(sum.len(), len);
        for (i, &value) in sum.iter().enumerate() {
            assert_eq!(
                value,
                (0..size).map(|pe| expected(i, pe, round)).sum::<u64>(),
                "sum rank={rank} round={round} i={i}"
            );
        }
        world.barrier();
        let gathered = unsafe { region.gather_all(0, len).block() };
        assert_eq!(gathered.len(), size * len);
        for pe in 0..size {
            for i in 0..len {
                assert_eq!(
                    gathered[pe * len + i],
                    expected(i, pe, round),
                    "gather rank={rank} round={round} source={pe} i={i}"
                );
            }
        }
        world.barrier();
        let input = if rank == root {
            BroadcastInput::root(0)
        } else {
            BroadcastInput::not_root(root)
        };
        let broadcast = unsafe { region.broadcast_from_pe(input, len).block() };
        if let Some(values) = broadcast {
            assert_eq!(values.len(), len);
            for (i, &value) in values.iter().enumerate() {
                assert_eq!(
                    value,
                    expected(i, root, round),
                    "broadcast rank={rank} round={round} i={i}"
                );
            }
        } else {
            assert_eq!(rank, root, "non-root must receive broadcast output");
        }
        world.barrier();
        // Cover small and larger algorithm selections, and all three completion paths.
        // A barrier follows each check before any PE can overwrite its input for the next op.
        for count in [1, 8, 1024, len, 32768] {
            let dst = world.alloc_shared_mem_region::<u64>(count).block();
            unsafe {
                for (i, value) in dst.as_mut_slice().iter_mut().enumerate() {
                    *value = expected(i, rank, round);
                }
            }
            world.barrier();
            let buffer = unsafe { LamellarBuffer::from_shared_memory_region(dst.clone()) };
            let handle = unsafe { region.sum_all_in_place(buffer) };
            match round {
                0 => handle.block(),
                1 => world.block_on(handle),
                _ => handle.spawn().block(),
            }
            unsafe {
                for (i, &value) in dst.as_slice().iter().enumerate() {
                    assert_eq!(
                        value,
                        (0..size).map(|pe| expected(i, pe, round)).sum::<u64>(),
                        "in-place sum rank={rank} round={round} count={count} i={i}"
                    );
                }
            }
            world.barrier();
            drop(dst);
        }

        // Floating-point inputs are exact integers here, so equality checks are reproducible.
        let floats = world.alloc_shared_mem_region::<f64>(len).block();
        for maximum in [false, true] {
            unsafe {
                for (i, value) in floats.as_mut_slice().iter_mut().enumerate() {
                    *value = expected(i, rank, round) as f64;
                }
            }
            world.barrier();
            let buffer = unsafe { LamellarBuffer::from_shared_memory_region(floats.clone()) };
            let handle = unsafe {
                if maximum {
                    floats.max_all_in_place(buffer)
                } else {
                    floats.sum_all_in_place(buffer)
                }
            };
            match round {
                0 => handle.block(),
                1 => world.block_on(handle),
                _ => handle.spawn().block(),
            }
            unsafe {
                for (i, &value) in floats.as_slice().iter().enumerate() {
                    let want = if maximum {
                        expected(i, size - 1, round) as f64
                    } else {
                        (0..size)
                            .map(|pe| expected(i, pe, round) as f64)
                            .sum::<f64>()
                    };
                    assert_eq!(
                        value, want,
                        "float in-place max={maximum} rank={rank} round={round} i={i}"
                    );
                }
            }
            world.barrier();
        }
        drop(floats);
        drop(region);
        world.barrier();
    }
    if rank == 0 {
        println!("large_collective_protocol_test: passed 3 rounds, {size} PEs, {len} u64 elements");
    }
}
