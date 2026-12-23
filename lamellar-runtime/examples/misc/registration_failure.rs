/// REG-ERR1 test (needs the test-only `test-fault-injection` feature): a collective memory registration that fails on
/// one PE must fail on every PE, with no hang and no panic, and leave the world usable.
///
/// `REG_ERR1_FAIL_PE` picks the failing PE (default: the last one). Cases, in order:
/// * `shared-sync`, `shared-data`: `try_alloc_shared_mem_region` with the registration of its collective sync area, then
///   of its data, failing on that PE;
/// * `external`: `try_register_external_shared_mem_region` failing on that PE;
/// * `subteam`: a shared region on the team of even PEs (members only), failing on its last member;
/// * then a shared region and the external range again, without a fault, with a put and a get checked on each.
///
/// Every PE prints `REGERR1 PASS pe=<pe>` (or `REGERR1 FAIL ...` and exits non-zero).
///
/// With the argument `array`, an `UnsafeArray` allocation fails on that PE instead. Arrays have no fallible constructor,
/// so every PE is expected to print the allocation error and abort (`REGERR1 ARRAY_UNEXPECTED_SUCCESS` would mean
/// the failure was missed).
use lamellar::__test_fault_injection as fault;
use lamellar::array::prelude::*;
use lamellar::memregion::prelude::*;

#[repr(align(4096))]
struct Page {
    _words: [u64; LEN],
}
const LEN: usize = 512;
static mut BUF: Page = Page { _words: [0; LEN] };

/// Checks that `res` is an error on every PE, naming the failing PE on the others. (rofi_c reports a failed collective
/// registration as ROFI's error -1 on every PE, without the failing PE.)
fn expect_failed<T>(
    case: &str,
    my_pe: usize,
    fail_pe: usize,
    res: Result<T, anyhow::Error>,
) -> bool {
    match res {
        Ok(_) => {
            println!("REGERR1 FAIL pe={my_pe} case={case}: the collective registration succeeded");
            false
        }
        Err(e) => {
            let msg = e.to_string();
            // ucx and libfabric name the failing PE; rofi_c returns ROFI's -1
            let named = if msg.starts_with("Fabric allocation error") {
                true
            } else if my_pe == fail_pe {
                msg.contains("on this PE")
            } else {
                msg.contains(&format!("on PE {fail_pe}"))
            };
            println!("REGERR1 case={case} pe={my_pe} err=\"{msg}\" names_failing_pe={named}");
            if !named {
                println!("REGERR1 FAIL pe={my_pe} case={case}: error does not name the failing PE");
            }
            named
        }
    }
}

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    let fail_pe: usize = std::env::var("REG_ERR1_FAIL_PE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(num_pes - 1);
    assert!(
        fail_pe < num_pes,
        "REG_ERR1_FAIL_PE must be below {num_pes}"
    );

    if std::env::args().nth(1).as_deref() == Some("array") {
        fault::fail_registration(fail_pe, 1);
        let _array =
            UnsafeArray::<u64>::new(world.team(), 1000 * num_pes, Distribution::Block).block();
        println!("REGERR1 ARRAY_UNEXPECTED_SUCCESS pe={my_pe}");
        std::process::exit(3);
    }

    let mut ok = true;
    for (case, skip) in [("shared-sync", 0), ("shared-data", 1)] {
        fault::fail_registration(fail_pe, skip);
        let res = world.try_alloc_shared_mem_region::<u64>(4096).block();
        fault::disarm();
        ok &= expect_failed(case, my_pe, fail_pe, res);
    }

    // `BUF` is only accessed through this pointer and the registered region, and lives for the whole program.
    let ptr = (&raw mut BUF).cast::<u64>();
    fault::fail_registration(fail_pe, 0);
    // SAFETY: `ptr..ptr+LEN` stays valid for the whole program.
    let res = unsafe { world.try_register_external_shared_mem_region::<u64>(ptr, LEN) }.block();
    fault::disarm();
    ok &= expect_failed("external", my_pe, fail_pe, res);

    let half = num_pes.div_ceil(2);
    let even_team = world.create_team_from_arch(StridedArch::new(0, 2, half));
    // `create_team_from_arch` returns a handle on every PE; only the members take part in the team's allocations
    if let Some(team) = even_team.as_ref().filter(|t| t.team_pe_id().is_ok()) {
        let team_fail_pe = 2 * (half - 1); // the team's last member, as a world PE
        fault::fail_registration(team_fail_pe, 0);
        let res = team.try_alloc_shared_mem_region::<u64>(1024).block();
        fault::disarm();
        ok &= expect_failed("subteam", my_pe, team_fail_pe, res);
    }
    world.barrier();

    // the world is still usable: a shared region and the external range, put and get on each
    let next = (my_pe + 1) % num_pes;
    match world.try_alloc_shared_mem_region::<u64>(4096).block() {
        Ok(region) => {
            // SAFETY: slot `my_pe` of the next PE's region is written only by this PE, and read after the barrier.
            unsafe { region.put(next, my_pe, 1_000 + my_pe as u64).block() };
            world.barrier();
            let prev = (my_pe + num_pes - 1) % num_pes;
            // SAFETY: the writer is done (barrier); this PE only reads its own copy.
            let got = unsafe { region.as_slice()[prev] };
            if got != 1_000 + prev as u64 {
                println!("REGERR1 FAIL pe={my_pe} case=after-shared: got {got}");
                ok = false;
            }
        }
        Err(e) => {
            println!("REGERR1 FAIL pe={my_pe} case=after-shared: {e}");
            ok = false;
        }
    }
    for i in 0..LEN {
        // SAFETY: `i < LEN`; nobody else touches this PE's copy before the registration's barrier.
        unsafe { *ptr.add(i) = (my_pe * 10_000 + i) as u64 };
    }
    // SAFETY: as above.
    match unsafe { world.try_register_external_shared_mem_region::<u64>(ptr, LEN) }.block() {
        Ok(region) => {
            // SAFETY: index 7 is in range and the peer does not write it.
            let got = unsafe { region.get(next, 7).block() };
            if got != (next * 10_000 + 7) as u64 {
                println!("REGERR1 FAIL pe={my_pe} case=after-external: got {got}");
                ok = false;
            }
            world.barrier();
        }
        Err(e) => {
            println!("REGERR1 FAIL pe={my_pe} case=after-external: {e}");
            ok = false;
        }
    }
    drop(even_team);
    world.barrier();
    if ok {
        println!("REGERR1 PASS pe={my_pe}");
    } else {
        std::process::exit(1);
    }
}
