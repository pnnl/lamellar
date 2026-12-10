//! LCH-6 (reproduced, fixed by H-20). `#[lamellar::main]` on a `main` that returns `Result` used to fail to
//! compile: the generated timing block around the world build swallowed the body's trailing `Ok(())`, so the
//! wrapper's `fn main() -> Result<..>` ended in `()`. The block's value is now returned. This is a trybuild
//! `pass` case in `tests/repro.rs`; `examples/hello_world/hello_world_result_main.rs` is the runnable form.

use std::error::Error;

#[lamellar::main]
fn main() -> Result<(), Box<dyn Error>> {
    let world = lamellar::LamellarWorldBuilder::new().build();
    println!("pe {} of {}", world.my_pe(), world.num_pes());
    Ok(())
}
