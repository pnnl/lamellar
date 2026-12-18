// Regression test for RDMA transfers whose local buffer lies in a different registered memory region than the
// remote one (LF-LLGB1): e.g. a LocalLockArray get_buffer, where the owning PE puts straight out of its array
// segment into the requester's receive buffer, or a put_buffer whose source is a SharedMemoryRegion. Every array
// type and transfer size (8 B .. 1 MiB) is moved between PE 0 and PE 1 and checked element by element.
//
//   rdma_local_mr_test [array|all] [op|all]
//   array: unsafe read_only local_lock global_lock atomic
//   op:    get_buffer get_buffer_pe get_into_shared put_vec put_shared put_one_sided put_pe_shared mr_put mr_get
#![allow(unused_unsafe)]
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;

const SIZES: [usize; 5] = [1, 64, 512, 8192, 131072]; // usize elements: 8 B, 512 B, 4 KiB, 64 KiB, 1 MiB
const LEN_PE: usize = 2 * 131072;

fn want(filter: &str, name: &str) -> bool {
    filter == "all" || filter == name
}

fn check(tag: &str, op: &str, n: usize, got: &[usize], expect: impl Fn(usize) -> usize) -> bool {
    let bad = (0..n).filter(|&j| got[j] != expect(j)).count();
    if got.len() != n || bad != 0 {
        println!(
            "CHECK {tag} {op} {n} FAIL len={} bad={bad} first={:?}",
            got.len(),
            got.iter().take(4).collect::<Vec<_>>()
        );
        false
    } else {
        println!("CHECK {tag} {op} {n} ok");
        true
    }
}

macro_rules! get_tests {
    ($world:ident, $a:ident, $tag:literal, $ops:ident, $fails:ident, $shared:ident) => {{
        if $world.my_pe() == 0 {
            let base = LEN_PE; // PE 1's first element (Block)
            for &n in &SIZES {
                if want(&$ops, "get_buffer") {
                    let v = unsafe { $a.get_buffer(base, n) }.block();
                    $fails += !check($tag, "get_buffer", n, &v, |j| base + j) as usize;
                }
                if want(&$ops, "get_buffer_pe") {
                    let v = unsafe { $a.get_buffer_pe(1, 0, n) }.block();
                    $fails += !check($tag, "get_buffer_pe", n, &v, |j| base + j) as usize;
                }
                if want(&$ops, "get_into_shared") {
                    let dst = $shared.sub_region(0..n);
                    unsafe { dst.as_mut_slice() }.fill(usize::MAX);
                    let buf = unsafe { LamellarBuffer::from_shared_memory_region(dst.clone()) };
                    unsafe { $a.get_into_buffer(base, buf) }.block();
                    let v = unsafe { dst.as_slice() }.to_vec();
                    $fails += !check($tag, "get_into_shared", n, &v, |j| base + j) as usize;
                }
            }
        }
        $world.barrier();
    }};
}

macro_rules! put_tests {
    ($world:ident, $a:ident, $tag:literal, $ops:ident, $fails:ident, $shared:ident) => {{
        if $world.my_pe() == 0 {
            let base = LEN_PE;
            let one_sided = $world.alloc_one_sided_mem_region::<usize>(LEN_PE);
            for &n in &SIZES {
                // each source kind writes its own marker, read back with get_buffer
                let kinds: [(&str, usize); 4] = [
                    ("put_vec", 1 << 40),
                    ("put_shared", 2 << 40),
                    ("put_one_sided", 3 << 40),
                    ("put_pe_shared", 4 << 40),
                ];
                for (op, mark) in kinds {
                    if !want(&$ops, op) {
                        continue;
                    }
                    let vals = (0..n).map(|j| mark + n + j).collect::<Vec<_>>();
                    match op {
                        "put_vec" => unsafe { $a.put_buffer(base, vals) }.block(),
                        "put_shared" => {
                            let src = $shared.sub_region(0..n);
                            unsafe { src.as_mut_slice() }.copy_from_slice(&vals);
                            unsafe { $a.put_buffer(base, &src) }.block();
                        }
                        "put_one_sided" => {
                            let src = one_sided.sub_region(0..n);
                            unsafe { src.as_mut_slice() }.copy_from_slice(&vals);
                            unsafe { $a.put_buffer(base, &src) }.block();
                        }
                        _ => {
                            let src = $shared.sub_region(0..n);
                            unsafe { src.as_mut_slice() }.copy_from_slice(&vals);
                            unsafe { $a.put_pe_buffer(1, 0, &src) }.block();
                        }
                    }
                    $a.wait_all();
                    let v = unsafe { $a.get_buffer(base, n) }.block();
                    $fails += !check($tag, op, n, &v, |j| mark + n + j) as usize;
                }
            }
        }
        $world.barrier();
    }};
}

fn new_array(world: &LamellarWorld) -> UnsafeArray<usize> {
    let a = UnsafeArray::<usize>::new(world, LEN_PE * world.num_pes(), Distribution::Block).block();
    let start = world.my_pe() * LEN_PE;
    unsafe {
        for (i, x) in a.local_as_mut_slice().iter_mut().enumerate() {
            *x = start + i;
        }
    }
    world.barrier();
    a
}

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arrays = args.get(1).cloned().unwrap_or_else(|| "all".into());
    let ops = args.get(2).cloned().unwrap_or_else(|| "all".into());
    let world = LamellarWorldBuilder::new().build();
    assert!(world.num_pes() >= 2, "run with at least 2 PEs");
    let shared = world.alloc_shared_mem_region::<usize>(LEN_PE).block();
    let mut fails = 0usize;

    if want(&arrays, "unsafe") {
        let a = new_array(&world);
        get_tests!(world, a, "unsafe", ops, fails, shared);
        put_tests!(world, a, "unsafe", ops, fails, shared);
    }
    if want(&arrays, "read_only") {
        let a = new_array(&world).into_read_only().block();
        get_tests!(world, a, "read_only", ops, fails, shared);
    }
    if want(&arrays, "local_lock") {
        let a = new_array(&world).into_local_lock().block();
        get_tests!(world, a, "local_lock", ops, fails, shared);
        put_tests!(world, a, "local_lock", ops, fails, shared);
    }
    if want(&arrays, "global_lock") {
        let a = new_array(&world).into_global_lock().block();
        get_tests!(world, a, "global_lock", ops, fails, shared);
        put_tests!(world, a, "global_lock", ops, fails, shared);
    }
    if want(&arrays, "atomic") {
        let a = new_array(&world).into_atomic().block();
        get_tests!(world, a, "atomic", ops, fails, shared);
        put_tests!(world, a, "atomic", ops, fails, shared);
    }
    // memregion to memregion: the local side is another (one-sided) region than the remote shared one
    if want(&arrays, "memregion") {
        let remote = world.alloc_shared_mem_region::<usize>(LEN_PE).block();
        let local = world.alloc_shared_mem_region::<usize>(LEN_PE).block();
        let half = LEN_PE / 2; // mr_get reads the upper half, which mr_put never writes
        unsafe { remote.as_mut_slice() }
            .iter_mut()
            .enumerate()
            .for_each(|(i, x)| *x = (6 << 40) + i);
        world.barrier();
        if world.my_pe() == 0 {
            for &n in &SIZES {
                if want(&ops, "mr_put") {
                    let src = local.sub_region(0..n);
                    unsafe { src.as_mut_slice() }
                        .iter_mut()
                        .enumerate()
                        .for_each(|(j, x)| *x = (5 << 40) + n + j);
                    unsafe { remote.put_buffer(1, 0, &src) }.block();
                    let v = unsafe { remote.get_buffer(1, 0, n) }.block();
                    fails += !check("memregion", "mr_put", n, &v, |j| (5 << 40) + n + j) as usize;
                }
                if want(&ops, "mr_get") {
                    let dst = local.sub_region(0..n);
                    unsafe { dst.as_mut_slice() }.fill(usize::MAX);
                    let buf = unsafe { LamellarBuffer::from_shared_memory_region(dst.clone()) };
                    unsafe { remote.get_into_buffer(1, half, buf) }.block();
                    let v = unsafe { dst.as_slice() }.to_vec();
                    fails +=
                        !check("memregion", "mr_get", n, &v, |j| (6 << 40) + half + j) as usize;
                }
            }
        }
        world.barrier();
    }
    world.barrier();
    if world.my_pe() == 0 {
        println!("RESULT fails={fails}");
    }
    assert_eq!(fails, 0, "{fails} transfers returned wrong data");
}
