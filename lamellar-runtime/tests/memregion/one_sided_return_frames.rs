//! Regression for per-payload OneSided region credits in deferred AM results.
//!
//! Run as the `one_sided_return_frames` example with at least four PEs. It uses
//! normal wait_all/teardown, not a finite-poll diagnostic or process::exit.
use lamellar::active_messaging::prelude::*;
use lamellar::memregion::prelude::*;
use lamellar::{LamellarEnv, LamellarTaskGroup, LamellarWorld};
use std::io::Write;
use std::sync::Mutex;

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

fn phase(world: &LamellarWorld, message: &str) {
    if let Ok(dir) = std::env::var("RETURN_FIX_EVIDENCE") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::Path::new(&dir).join(format!("rank-{}-phases.log", world.my_pe())))
            .unwrap();
        writeln!(file, "{message}").unwrap();
        file.flush().unwrap();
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
    // Optional native runtime trace: enables the existing accounting events only.
    // No production counters or trace points are changed for the regression.
    if std::env::var_os("RETURN_FIX_TRACE").is_some() {
        let rank = lamellar::pe_id().unwrap();
        let dir = std::path::PathBuf::from(std::env::var("RETURN_FIX_EVIDENCE").unwrap());
        let file = std::fs::File::create(dir.join(format!("rank-{rank}-trace.log"))).unwrap();
        tracing_subscriber::fmt()
            .with_env_filter("off,mem_region_lifetime=trace")
            .with_writer(Mutex::new(file))
            .with_ansi(false)
            .with_target(true)
            .init();
    }
    let world = LamellarWorldBuilder::new().build();
    assert_eq!(world.num_pes(), 4);
    let group = LamellarTaskGroup::new(&world);
    let mut stats = (0usize, 0usize);
    let mut records = Vec::new();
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
                    let label = format!("{path}/shape{shape}/retain{retain}/mode{mode}");
                    phase(&world, &format!("START {label}"));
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
                    phase(&world, &format!("DROP {label}"));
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
                        phase(&world, &format!("DRAIN {label} counters={counters}"));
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
                    phase(&world, &format!("DONE {label} counters={counters}"));
                    records.push(label);
                }
            }
        }
    }
    drop(group);
    world.wait_all();
    world.barrier();
    if let Ok(dir) = std::env::var("RETURN_FIX_EVIDENCE") {
        let pe = world.my_pe();
        let run = std::env::var("RETURN_FIX_RUN_ID").unwrap();
        let partial = std::path::Path::new(&dir).join(format!("rank-{pe}.partial"));
        let final_path = std::path::Path::new(&dir).join(format!("rank-{pe}.json"));
        let mut file = std::fs::File::create(&partial).unwrap();
        // Labels/run IDs contain only ASCII identifiers generated by this test/driver.
        let labels = records
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(",");
        write!(file, "{{\"schema\":1,\"complete\":true,\"run_id\":\"{run}\",\"rank\":{pe},\"checks\":{},\"failures\":{},\"records\":[{labels}]}}", stats.0, stats.1).unwrap();
        file.flush().unwrap();
        file.sync_all().unwrap();
        drop(file);
        std::fs::rename(partial, final_path).unwrap();
    }
    world.barrier();
    println!(
        "return_frames PE {}: {} checks, {} failures",
        world.my_pe(),
        stats.0,
        stats.1
    );
}
