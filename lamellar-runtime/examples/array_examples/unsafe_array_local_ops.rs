/// Checks the `UnsafeArray` single-element operations, including the shortcut for elements owned by the calling PE
/// (plain local read-modify-write, handles that are complete at creation). Each PE works on its own interleaved set
/// of indices, so some are local and some remote, and nothing races.
use lamellar::array::prelude::*;

macro_rules! expect {
    ($ok:expr, $what:expr, $got:expr, $want:expr) => {
        if $got != $want {
            println!("  FAILED {} : got {:?}, expected {:?}", $what, $got, $want);
            $ok = false;
        }
    };
}

#[lamellar::main]
fn main() {
    let world = LamellarWorldBuilder::new().build();
    let num_pes = world.num_pes();
    let my_pe = world.my_pe();
    let len = num_pes * 16;
    let array = UnsafeArray::<usize>::new(&world, len, Distribution::Block).block();
    let mut ok = true;
    let mine: Vec<usize> = (0..len).filter(|i| i % num_pes == my_pe).collect();
    let local_cnt = mine
        .iter()
        .filter(|i| array.pe_and_offset_for_global_index(**i).map(|(pe, _)| pe) == Some(my_pe))
        .count();
    println!(
        "PE {my_pe}: {} indices, {local_cnt} owned locally",
        mine.len()
    );
    array.barrier();
    unsafe {
        for &i in &mine {
            array.blocking_store(i, 10);
            array.blocking_add(i, 5); // 15
            array.add(i, 1).block(); // 16
            array.add(i, 1).spawn().block(); // 17
            array.add_unmanaged(i, 1); // 18
            array.blocking_sub(i, 3); // 15
            array.sub(i, 1).block(); // 14
            array.sub_unmanaged(i, 1); // 13
            array.wait_all();
            expect!(ok, "after add/sub", array.blocking_fetch_add(i, 0), 13);
            expect!(ok, "fetch_add", array.fetch_add(i, 2).block(), 13); // 15
            expect!(
                ok,
                "fetch_add spawn",
                array.fetch_add(i, 1).spawn().block(),
                15
            ); // 16
            expect!(ok, "blocking_fetch_add", array.blocking_fetch_add(i, 4), 16); // 20
            expect!(ok, "fetch_sub", array.fetch_sub(i, 5).block(), 20); // 15
            expect!(ok, "blocking_fetch_sub", array.blocking_fetch_sub(i, 5), 15); // 10
            array.mul(i, 3).block(); // 30
            array.blocking_mul(i, 2); // 60
            array.mul_unmanaged(i, 1);
            array.wait_all();
            expect!(ok, "fetch_mul", array.fetch_mul(i, 2).block(), 60); // 120
            expect!(
                ok,
                "blocking_fetch_mul",
                array.blocking_fetch_mul(i, 1),
                120
            );
            expect!(ok, "after mul", array.blocking_fetch_add(i, 0), 120);
            array.blocking_store(i, 0b1100);
            array.bit_and(i, 0b0110).block(); // 0100
            array.blocking_bit_or(i, 0b0001); // 0101
            array.bit_xor_unmanaged(i, 0b1111); // 1010
            array.wait_all();
            expect!(ok, "bitwise", array.blocking_fetch_add(i, 0), 0b1010);
            expect!(
                ok,
                "fetch_bit_and",
                array.fetch_bit_and(i, 0b0010).block(),
                0b1010
            ); // 0010
            expect!(
                ok,
                "fetch_bit_or",
                array.blocking_fetch_bit_or(i, 0b0101),
                0b0010
            ); // 0111
            expect!(
                ok,
                "fetch_bit_xor",
                array.fetch_bit_xor(i, 0b0001).spawn().block(),
                0b0111
            ); // 0110
            expect!(ok, "swap", array.swap(i, 77).block(), 0b0110);
            expect!(ok, "blocking_swap", array.blocking_swap(i, 78), 77);
            expect!(
                ok,
                "cas ok",
                array.compare_exchange(i, 78, 79).block(),
                Ok::<usize, usize>(78)
            );
            expect!(
                ok,
                "cas fail",
                array.compare_exchange(i, 78, 80).block(),
                Err::<usize, usize>(79)
            );
            expect!(
                ok,
                "blocking cas ok",
                array.blocking_compare_exchange(i, 79, 81),
                Ok::<usize, usize>(79)
            );
            expect!(
                ok,
                "blocking cas fail",
                array.blocking_compare_exchange(i, 79, 82),
                Err::<usize, usize>(81)
            );
            expect!(ok, "final", array.blocking_fetch_add(i, 0), 81);
        }
    }
    array.barrier();
    println!(
        "PE {my_pe}: unsafe array local-op test {}",
        if ok { "PASSED" } else { "FAILED" }
    );
    if !ok {
        std::process::exit(1);
    }
}
