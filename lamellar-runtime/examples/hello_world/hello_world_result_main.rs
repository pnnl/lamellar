//! A `#[lamellar::main]` whose `main` returns `Result`, so an error in setup or in the application can
//! propagate with `?` instead of `unwrap`. The macro accepts a unit return or any `Result<(), E>` (the path may
//! be `Result`, `std::result::Result`, `anyhow::Result`, ...). Under the launcher the parent process returns
//! `Ok(())` once the PEs have run; each PE returns what its body returns.
//!
//! Run with, for example, `cargo run --example hello_world_result_main -- -- --pes 2`.

use std::error::Error;

use lamellar::ActiveMessaging;

#[lamellar::main]
fn main() -> Result<(), Box<dyn Error>> {
    let world = lamellar::LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    // Something that can fail: parse an optional limit from the environment.
    let limit: usize = std::env::var("HELLO_WORLD_LIMIT")
        .map(|s| s.parse())
        .unwrap_or(Ok(8))?;
    if num_pes > limit {
        return Err(format!("{num_pes} PEs exceeds HELLO_WORLD_LIMIT={limit}").into());
    }
    world.barrier();
    println!("Hello from PE {my_pe} of {num_pes}");
    world.barrier();
    Ok(())
}
