//! LI-14: gets into unregistered (`Vec`) destinations, and `get_buffer`, over ranges that span several PEs, start and
//! end at odd offsets and are larger than one staging block. Run it with a small `LAMELLAR_RDMA_STAGING_MAX` (for
//! example 4096) so the libfabric backend stages these gets in many pieces, and with the default.
//!
//! Usage: `large_get_test [len_per_pe]` (default 100003 elements per PE). Prints `large_get ok` on every PE.
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;

fn expect(what: &str, start: usize, data: &[u64], bad: &mut usize) {
    for (i, v) in data.iter().enumerate() {
        let want = (start + i) as u64 * 3 + 1;
        if *v != want {
            if *bad < 5 {
                println!(
                    "WRONG RESULT {what}: index {} got {v} want {want}",
                    start + i
                );
            }
            *bad += 1;
        }
    }
}

fn run(world: &LamellarWorld, dist: Distribution, len_per_pe: usize) -> usize {
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let len = len_per_pe * num_pes;
    let array: UnsafeArray<u64> = UnsafeArray::new(world, len, dist).block();
    unsafe {
        array
            .dist_iter_mut()
            .enumerate()
            .for_each(|(i, x)| *x = i as u64 * 3 + 1)
            .block();
    }
    array.barrier();
    let mut bad = 0;
    // ranges: everything, an odd start to an odd end across every PE, and a short one inside one PE
    let ranges = [
        (0, len),
        (7, len - 7 - 5),
        (len_per_pe / 2, len_per_pe),
        (3, 1),
    ];
    let tag = format!("{dist:?}");
    for &(start, n) in &ranges {
        let n = n.min(len - start);
        unsafe {
            let v = array.blocking_get_buffer(start, n);
            expect(
                &format!("{tag} blocking_get_buffer {start}+{n}"),
                start,
                &v,
                &mut bad,
            );
            let v = array.get_buffer(start, n).block();
            expect(
                &format!("{tag} get_buffer {start}+{n}"),
                start,
                &v,
                &mut bad,
            );
            let v = world.block_on(array.get_buffer(start, n).spawn());
            expect(
                &format!("{tag} get_buffer.spawn {start}+{n}"),
                start,
                &v,
                &mut bad,
            );

            let mut buf = LamellarBuffer::from_vec(world, vec![0u64; n]);
            let h = buf.split_off(0);
            array.get_into_buffer(start, h).block();
            let v = buf.try_unwrap().expect("sole handle");
            expect(
                &format!("{tag} get_into_buffer {start}+{n}"),
                start,
                &v,
                &mut bad,
            );

            let mut buf = LamellarBuffer::from_vec(world, vec![0u64; n]);
            let h = buf.split_off(0);
            world.block_on(array.get_into_buffer(start, h).spawn());
            let v = buf.try_unwrap().expect("sole handle");
            expect(
                &format!("{tag} get_into_buffer.spawn {start}+{n}"),
                start,
                &v,
                &mut bad,
            );

            let mut buf = LamellarBuffer::from_vec(world, vec![0u64; n]);
            let h = buf.split_off(0);
            array.blocking_get_into_buffer(start, h);
            let v = buf.try_unwrap().expect("sole handle");
            expect(
                &format!("{tag} blocking_get_into_buffer {start}+{n}"),
                start,
                &v,
                &mut bad,
            );

            let mut buf = LamellarBuffer::from_vec(world, vec![0u64; n]);
            let h = buf.split_off(0);
            array.get_into_buffer_unmanaged(start, h);
            array.wait_all();
            let v = buf.try_unwrap().expect("sole handle");
            expect(
                &format!("{tag} get_into_buffer_unmanaged {start}+{n}"),
                start,
                &v,
                &mut bad,
            );
        }
    }
    // per-PE forms, on the whole array only (offsets are per-PE local indices)
    if matches!(dist, Distribution::Block) {
        for pe in 0..num_pes {
            let base = pe * len_per_pe;
            let (off, n) = (5, len_per_pe - 5 - 2);
            unsafe {
                let v = array.blocking_get_buffer_pe(pe, off, n);
                expect(
                    &format!("blocking_get_buffer_pe {pe}"),
                    base + off,
                    &v,
                    &mut bad,
                );
                let v = array.get_buffer_pe(pe, off, n).block();
                expect(&format!("get_buffer_pe {pe}"), base + off, &v, &mut bad);

                let mut buf = LamellarBuffer::from_vec(world, vec![0u64; n]);
                let h = buf.split_off(0);
                array.get_into_buffer_pe(pe, off, h).block();
                let v = buf.try_unwrap().expect("sole handle");
                expect(
                    &format!("get_into_buffer_pe {pe}"),
                    base + off,
                    &v,
                    &mut bad,
                );

                let mut buf = LamellarBuffer::from_vec(world, vec![0u64; n]);
                let h = buf.split_off(0);
                array.blocking_get_into_buffer_pe(pe, off, h);
                let v = buf.try_unwrap().expect("sole handle");
                expect(
                    &format!("blocking_get_into_buffer_pe {pe}"),
                    base + off,
                    &v,
                    &mut bad,
                );

                let mut buf = LamellarBuffer::from_vec(world, vec![0u64; n]);
                let h = buf.split_off(0);
                array.get_into_buffer_unmanaged_pe(pe, off, h);
                array.wait_all();
                let v = buf.try_unwrap().expect("sole handle");
                expect(
                    &format!("get_into_buffer_unmanaged_pe {pe}"),
                    base + off,
                    &v,
                    &mut bad,
                );
            }
        }
    }
    array.barrier();
    let _ = my_pe;
    bad
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let len_per_pe = args
        .get(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(100_003usize);
    let world = LamellarWorldBuilder::new().build();
    let bad = run(&world, Distribution::Block, len_per_pe)
        + run(&world, Distribution::Cyclic, len_per_pe);
    world.barrier();
    if bad == 0 {
        println!("large_get ok pe {} of {}", world.my_pe(), world.num_pes());
    } else {
        println!(
            "large_get FAILED pe {}: {bad} wrong elements",
            world.my_pe()
        );
        std::process::exit(1);
    }
}
