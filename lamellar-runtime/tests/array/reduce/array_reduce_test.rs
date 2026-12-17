//! ------------Lamellar Test: array reductions -------------------
//! Runs every builtin reduction on every array type against values computed from the fill formula (see
//! `reduce_cases.rs`): native and generic atomic element types, Block and Cyclic, lengths that leave PEs with empty or
//! uneven local parts, sub-arrays, on the world and on the team of the odd PEs. Answers must be exact.
//!
//! usage: array_reduce_test            (any number of PEs; the sub-team part needs at least 2)
//! Prints one MISMATCH line per wrong answer and "array_reduce_test: N cases on <team>, M mismatches" per team; panics
//! if any answer is wrong.
//! -----------------------------------------------------------------
#![allow(unused_unsafe)] // the same macro calls the `unsafe fn` reductions of UnsafeArray and the safe ones of the others

include!("reduce_cases.rs");

#[lamellar::main]
fn main() {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let num_pes = world.num_pes();
    let my_pe = world.my_pe();
    let mut bad = 0;
    let (out, cases) = reduce_cases(&world.team(), "world");
    for l in &out {
        println!("[pe {my_pe}] {l}");
    }
    println!(
        "[pe {my_pe}] array_reduce_test: {cases} cases on world ({num_pes} PEs), {} mismatches",
        out.len()
    );
    bad += out.len();
    world.barrier();
    if num_pes >= 2 {
        // the odd PEs: 1, 3, ...
        let team = world.create_team_from_arch(lamellar::StridedArch::new(1, 2, num_pes / 2));
        if let Some(team) = team.as_ref().filter(|t| t.team_pe_id().is_ok()) {
            let (out, cases) = reduce_cases(team, "odd-pes");
            for l in &out {
                println!("[pe {my_pe}] {l}");
            }
            println!(
                "[pe {my_pe}] array_reduce_test: {cases} cases on odd-pes ({} PEs), {} mismatches",
                team.num_pes(),
                out.len()
            );
            bad += out.len();
        }
        world.barrier();
    }
    assert_eq!(
        bad, 0,
        "array_reduce_test: {bad} wrong reduction results on PE {my_pe}"
    );
}
