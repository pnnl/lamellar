//! LCH-6 (reproduced). `#[lamellar::main]` on a `main` that returns `Result` does not compile: the generated
//! wrapper assumes a unit return. This is registered as a `compile_fail` case in `tests/repro.rs`; when H-20
//! makes the macro accept a `Result`-returning `main` (and any path ending in `Result`), flip it to `pass` and
//! add a `Result`-returning example so it stays fixed.

use std::error::Error;

#[lamellar::main]
fn main() -> Result<(), Box<dyn Error>> {
    let world = lamellar::LamellarWorldBuilder::new().build();
    println!("pe {} of {}", world.my_pe(), world.num_pes());
    Ok(())
}
