//! TEAM-DROP-WARN1: the warnings printed when the last `LamellarWorld` handle is dropped while a team handle is alive.
//!
//! The world's drop waits until every handle to the world team is dropped on the PE. A handle dropped later on the same
//! thread (an `Arc<LamellarTeam>` from `world.team()` that outlives an explicit `drop(world)`) is never reached, and the
//! program used to hang at exit without a message. The drop now names the live team handles at once, and warns again
//! after `LAMELLAR_DEADLOCK_WARNING_TIMEOUT` seconds of waiting.
//!
//! `TEAM_DROP_CASE` selects the shape (run with at least two PEs):
//! - `clean`: the world team handle and a sub-team are dropped before the world; no warning.
//! - `world_team`: a thread holds `world.team()` for 3 s while the main thread drops the world; both warnings, then the
//!   drop completes when the thread lets the handle go.
//! - `sub_team`: as `world_team`, with a sub-team of the even PEs.
//! - `hang`: `world.team()` outlives `drop(world)` on the main thread (the lamellar-lseda shape). This never exits; it is
//!   for a manual check that the warning is printed, under a launcher timeout. Not run by the cargo test.
//!
//! `LAMELLAR_DEADLOCK_WARNING_TIMEOUT=1 TEAM_DROP_CASE=world_team ./team_drop_warn_test -- --pes 2`

use std::time::Duration;

use lamellar::active_messaging::prelude::*;

#[lamellar::main]
fn main() {
    let case = std::env::var("TEAM_DROP_CASE").unwrap_or_else(|_| "clean".to_string());
    let world = LamellarWorldBuilder::new().build();
    let my_pe = world.my_pe();
    let num_pes = world.num_pes();
    world.barrier();
    match case.as_str() {
        "clean" => {
            let team = world.team();
            let sub = world.create_team_from_arch(StridedArch::new(0, 2, num_pes.div_ceil(2)));
            team.barrier();
            drop(sub);
            drop(team);
            drop(world);
        }
        "world_team" => {
            let team = world.team();
            let holder = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                drop(team);
            });
            drop(world);
            holder.join().expect("holder thread panicked");
        }
        "sub_team" => {
            let sub = world.create_team_from_arch(StridedArch::new(0, 2, num_pes.div_ceil(2)));
            let holder = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                drop(sub);
            });
            drop(world);
            holder.join().expect("holder thread panicked");
        }
        "hang" => {
            let team = world.team();
            drop(world);
            drop(team);
        }
        other => panic!("unknown TEAM_DROP_CASE {other:?}"),
    }
    println!("PE {my_pe}: team_drop_warn {case} done");
}
