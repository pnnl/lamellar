//! Regression for per-payload OneSided region credits in deferred AM results.
//!
//! Run as the `one_sided_return_frames` example with at least four PEs. It uses
//! normal wait_all/teardown, not a finite-poll diagnostic or process::exit.
use lamellar::active_messaging::prelude::*;
use lamellar::memregion::prelude::*;
use lamellar::{LamellarTaskGroup, LamellarWorld};

#[lamellar::AmData(Clone, Debug)]
struct ReturnedRegions {
    direct: Vec<OneSidedMemoryRegion<u64>>,
    nested: Vec<(usize, Vec<OneSidedMemoryRegion<u64>>)>,
    responder: usize,
}
#[lamellar::AmData(Clone, Debug)]
struct ReturnRegions {
    first: OneSidedMemoryRegion<u64>,
    second: OneSidedMemoryRegion<u64>,
    shape: usize,
}
#[lamellar::am]
impl LamellarAM for ReturnRegions {
    async fn exec(&self) -> ReturnedRegions {
        let nested = match self.shape {
            0 => vec![],
            1 => vec![(0, vec![self.first.clone(), self.first.clone()])],
            2 => vec![
                (0, vec![self.first.clone()]),
                (1, vec![self.second.clone(), self.second.clone()]),
            ],
            _ => unreachable!(),
        };
        ReturnedRegions {
            direct: vec![self.first.clone()],
            nested,
            responder: lamellar::current_pe,
        }
    }
}
#[lamellar::AmData(Clone, Debug)]
struct Ping;
#[lamellar::am]
impl LamellarAM for Ping {
    async fn exec(&self) -> usize {
        lamellar::current_pe
    }
}

fn check<T: PartialEq + std::fmt::Debug>(
    stats: &mut (usize, usize),
    actual: T,
    expected: T,
    label: &str,
) {
    stats.0 += 1;
    if actual != expected {
        stats.1 += 1;
        eprintln!("return_frames MISMATCH {label}: actual={actual:?} expected={expected:?}");
    }
}
fn values(origin: usize, which: usize) -> Vec<u64> {
    (0..8)
        .map(|i| 0x11223300 + origin as u64 * 100 + which as u64 * 10 + i)
        .collect()
}
fn verify(
    world: &LamellarWorld,
    result: &ReturnedRegions,
    responder: usize,
    shape: usize,
    stats: &mut (usize, usize),
) {
    check(stats, result.responder, responder, "responding-PE");
    check(stats, result.direct.len(), 1, "direct-length");
    check(
        stats,
        result.nested.len(),
        [0, 1, 2][shape],
        "nested-length",
    );
    let want = values(world.my_pe(), 0);
    for region in &result.direct {
        check(
            stats,
            unsafe { region.get_buffer(0, 8) }.block(),
            want.clone(),
            "direct-data",
        );
    }
    for (which, regions) in &result.nested {
        check(
            stats,
            regions.len(),
            if shape == 1 || *which == 1 { 2 } else { 1 },
            "nested-clones",
        );
        for region in regions {
            check(
                stats,
                unsafe { region.get_buffer(0, 8) }.block(),
                values(world.my_pe(), *which),
                "nested-data",
            );
        }
    }
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    assert_eq!(world.num_pes(), 4);
    let group = LamellarTaskGroup::new(&world);
    let mut stats = (0usize, 0usize);
    for path in [
        "single",
        "multi",
        "group-single",
        "group-multi",
        "local",
        "group-local",
    ] {
        for shape in 0..3 {
            for retain in [false, true] {
                for mode in 0..3 {
                    let first = world.alloc_one_sided_mem_region::<u64>(8);
                    let second = world.alloc_one_sided_mem_region::<u64>(8);
                    // Initialize before serialization; no rank mutates either source during reads.
                    unsafe {
                        first.local_copy_from_slice(&values(world.my_pe(), 0));
                        second.local_copy_from_slice(&values(world.my_pe(), 1));
                    }
                    let retained = if retain {
                        Some((first.clone(), second.clone()))
                    } else {
                        None
                    };
                    let am = ReturnRegions {
                        first,
                        second,
                        shape,
                    };
                    let next = (world.my_pe() + 1) % world.num_pes();
                    let results = match path {
                        "single" => {
                            let request = world.exec_am_pe(next, am);
                            vec![match mode {
                                0 => request.block(),
                                1 => request.spawn().block(),
                                _ => world.block_on(request),
                            }]
                        }
                        "multi" => {
                            let request = world.exec_am_all(am);
                            match mode {
                                0 => request.block(),
                                1 => request.spawn().block(),
                                _ => world.block_on(request),
                            }
                        }
                        "group-single" => {
                            let request = group.exec_am_pe(next, am);
                            vec![match mode {
                                0 => request.block(),
                                1 => request.spawn().block(),
                                _ => world.block_on(request),
                            }]
                        }
                        "group-multi" => {
                            let request = group.exec_am_all(am);
                            match mode {
                                0 => request.block(),
                                1 => request.spawn().block(),
                                _ => world.block_on(request),
                            }
                        }
                        "local" => {
                            let request = world.exec_am_pe(world.my_pe(), am);
                            vec![match mode {
                                0 => request.block(),
                                1 => request.spawn().block(),
                                _ => world.block_on(request),
                            }]
                        }
                        "group-local" => {
                            let request = group.exec_am_pe(world.my_pe(), am);
                            vec![match mode {
                                0 => request.block(),
                                1 => request.spawn().block(),
                                _ => world.block_on(request),
                            }]
                        }
                        _ => unreachable!(),
                    };
                    check(
                        &mut stats,
                        results.len(),
                        if path.ends_with("multi") { 4 } else { 1 },
                        "frame-count",
                    );
                    for (index, result) in results.iter().enumerate() {
                        let responder = if path.ends_with("multi") {
                            index
                        } else if path.ends_with("local") {
                            world.my_pe()
                        } else {
                            next
                        };
                        verify(&world, result, responder, shape, &mut stats);
                    }
                    // Keep all distinct PE payloads alive together before releasing them; deduplication
                    // must be per payload, not across the aggregate returned vector.
                    drop(results);
                    drop(retained);
                    world.wait_all();
                    world.barrier();
                    // Request Debug exposes the real team/world outstanding counters without
                    // production instrumentation. This newly constructed ping is not launched yet.
                    let request = world.exec_am_pe(world.my_pe(), Ping {});
                    // A peer's last drop can enqueue a release after this rank's first wait
                    // returned. Drain that real follow-on work before taking a zero snapshot;
                    // do not mistake a live release AM for a permanently leaked request.
                    let counters = loop {
                        world.wait_all();
                        let counters = format!("{request:?}");
                        if counters.contains("team_outstanding_reqs: 0 ")
                            && counters.contains("world_outstanding_reqs 0 ")
                        {
                            break counters;
                        }
                    };
                    check(
                        &mut stats,
                        counters.contains("team_outstanding_reqs: 0 "),
                        true,
                        "team-drained",
                    );
                    check(
                        &mut stats,
                        counters.contains("world_outstanding_reqs 0 "),
                        true,
                        "world-drained",
                    );
                    // No rank launches its next Ping until every rank has a drained snapshot.
                    world.barrier();
                    check(&mut stats, request.block(), world.my_pe(), "local-control");
                    world.wait_all();
                    world.barrier();
                }
            }
        }
    }
    drop(group);
    world.wait_all();
    world.barrier();
    world.barrier();
    println!(
        "return_frames PE {}: {} checks, {} failures",
        world.my_pe(),
        stats.0,
        stats.1
    );
}
