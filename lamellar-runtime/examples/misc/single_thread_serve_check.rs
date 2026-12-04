/// Does a PE keep serving incoming active messages while it waits inside a collective operation?
///
/// With the `single_thread` executor a PE has one thread. If a blocking wait inside a collective spins without running the
/// scheduler, the PE cannot execute an active message that a peer is blocked on, and that peer never arrives at the collective:
/// a hang. With every other executor the wait is masked by the other worker threads.
///
/// Shape of the test (needs at least 2 PEs):
///   * every PE except PE 0 enters the collective straight away (and spins there waiting for PE 0);
///   * PE 0 sleeps a moment so that the others are inside the collective, sends PE 1 an active message and blocks on the reply,
///     and only then enters the collective itself.
/// PE 1 can only answer if its wait inside the collective runs scheduler tasks.
///
/// Usage: `single_thread_serve_check <scenario>` with `LAMELLAR_EXECUTOR=single_thread`; scenario is one of
///   world_barrier   control: `world.barrier()` (runs the scheduler while it waits)
///   alloc_array     collective array allocation on the world team
///   alloc_region    collective shared memory region allocation
///   barrier_handle  `world.block_on(world.async_barrier())`, waiting on a barrier handle
///   subteam_array   create a sub team (all PEs) and allocate an array on it
///   darc_new        collective Darc creation
///   sum_all         array collective (sum_all)
///   subteam_sum_all array collective on a team of every PE but the last (needs 3 or more PEs)
///   darc_in_collective  a Darc's last remote reference is dropped by a message while the PE waits in a collective
///   into_atomic     collective array conversion (allocates the new array)
///   array_drop, region_drop, darc_drop, team_destroy   dropping the object is the collective step
///   panic_one_pe, panic_in_am   end in a deliberate panic on PE 1 (needs 2 or more PEs): the job must end, not hang
///   all             every scenario above in turn (each one gets its own check)
/// Exit status 0 and `PASSED` on every PE when no hang occurs; a hang shows up as the launcher's timeout.
use lamellar::ActiveMessaging;
use lamellar::array::prelude::*;
use lamellar::darc::prelude::*;
use lamellar::memregion::prelude::*;
use std::sync::Arc;
use std::time::Duration;

#[lamellar::AmData(Debug, Clone)]
struct Echo {
    from: usize,
}

#[lamellar::am]
impl LamellarAM for Echo {
    async fn exec(self) -> usize {
        self.from + 1000
    }
}

type State = Box<dyn std::any::Any>;

/// What every PE builds before the test starts (not timed, nobody is blocked yet).
fn setup(world: &LamellarWorld, scenario: &str) -> State {
    let num_pes = world.num_pes();
    match scenario {
        "sum_all" => {
            let array =
                UnsafeArray::<u64>::new(world.team(), 64 * num_pes, Distribution::Block).block();
            unsafe {
                array.dist_iter_mut().for_each(|x| *x = 1).block();
            }
            array.wait_all();
            array.barrier();
            Box::new(array)
        }
        // a team of every PE but the last one (so a strict subset; needs at least 3 PEs). `create_team_from_arch` returns
        // `Some` on every PE of the parent team, members or not, so only a member (`team_pe_id` is `Ok`) allocates on it.
        // The team handle is kept with the array: dropping a team is collective over its members.
        "subteam_sum_all" => {
            let team = world.create_team_from_arch(BlockedArch::new(0, num_pes - 1));
            let array = team
                .as_ref()
                .filter(|team| team.team_pe_id().is_ok())
                .map(|team| {
                    UnsafeArray::<u64>::new(team.clone(), 64 * (num_pes - 1), Distribution::Block)
                        .block()
                });
            Box::new((team, array))
        }
        // a Darc and an array: PE 0 sends the Darc to PE 1 inside a message, and every PE drops its own handle first, so the
        // only reference left is the message's; the cleanup that follows its drop runs as a task (a barrier) on PE 1 while
        // PE 1 waits inside the array collective
        "darc_in_collective" => {
            let darc = Darc::new(world, 0usize).block().expect("darc");
            let array =
                UnsafeArray::<u64>::new(world.team(), 64 * num_pes, Distribution::Block).block();
            Box::new((Some(darc), array))
        }
        "array_drop" | "into_atomic" => Box::new(
            UnsafeArray::<u64>::new(world.team(), 64 * num_pes, Distribution::Block).block(),
        ),
        "region_drop" => Box::new(world.alloc_shared_mem_region::<u8>(1024).block()),
        "darc_drop" => Box::new(GlobalRwDarc::new(world, 0usize).block().expect("darc")),
        "team_destroy" => Box::new(
            world
                .create_team_from_arch(BlockedArch::new(0, num_pes))
                .expect("every PE is a member of this team"),
        ),
        _ => Box::new(()),
    }
}

/// The collective step: PE 0 enters it only after PE 1 has answered a message, everyone else enters it at once.
/// An active message that only carries a Darc: when it has run, the receiving PE drops its reference.
#[lamellar::AmData(Debug, Clone)]
struct CarryDarc {
    darc: Darc<usize>,
}

#[lamellar::am]
impl LamellarAM for CarryDarc {
    async fn exec(self) {}
}

/// An active message that panics: with `panic_in_am` it makes PE 1 panic on a runtime thread.
#[lamellar::AmData(Debug, Clone)]
struct PanicAm {}

#[lamellar::am]
impl LamellarAM for PanicAm {
    async fn exec(self) {
        let pe = lamellar::current_pe;
        // written as a condition so the compiler does not see the end of the body as unreachable
        if pe != usize::MAX {
            panic!("deliberate panic in an active message on PE {pe}");
        }
    }
}

fn collective(world: &LamellarWorld, scenario: &str, state: State) {
    let num_pes = world.num_pes();
    match scenario {
        "world_barrier" => {
            world.barrier();
        }
        "barrier_handle" => {
            // the public way to wait on a barrier handle (its own blocking wait is crate-private)
            world.block_on(world.async_barrier());
        }
        "alloc_array" => {
            let _array =
                UnsafeArray::<u64>::new(world.team(), 64 * num_pes, Distribution::Block).block();
        }
        "alloc_region" => {
            let _region = world.alloc_shared_mem_region::<u8>(1024).block();
        }
        "subteam_array" => {
            let team = world
                .create_team_from_arch(BlockedArch::new(0, num_pes))
                .expect("every PE is a member of this team");
            let _array = UnsafeArray::<u64>::new(team, 64 * num_pes, Distribution::Block).block();
        }
        "darc_new" => {
            let _darc = GlobalRwDarc::new(world, 0usize).block().expect("darc");
        }
        "sum_all" => {
            let array = state.downcast::<UnsafeArray<u64>>().expect("array");
            let _ = unsafe { array.sum_all(0, 16).block() };
        }
        "darc_in_collective" => {
            let state = state
                .downcast::<(Option<Darc<usize>>, UnsafeArray<u64>)>()
                .expect("state");
            let (_, array) = *state;
            let _ = unsafe { array.sum_all(0, 16).block() };
        }
        "subteam_sum_all" => {
            let state = state
                .downcast::<(Option<Arc<LamellarTeam>>, Option<UnsafeArray<u64>>)>()
                .expect("state");
            let (team, array) = *state;
            if let Some(array) = &array {
                let _ = unsafe { array.sum_all(0, 16).block() };
            }
            drop(array);
            drop(team);
        }
        "into_atomic" => {
            let array = state.downcast::<UnsafeArray<u64>>().expect("array");
            let _ = (*array).into_atomic().block();
        }
        // dropping the object is the collective step
        "array_drop" | "region_drop" | "darc_drop" | "team_destroy" => drop(state),
        other => panic!("unknown scenario {other}"),
    }
}

fn check(world: &LamellarWorld, scenario: &str) {
    let my_pe = world.my_pe();
    let mut state = setup(world, scenario);
    // the Darc scenario: every PE but PE 0 drops its own handle now; PE 0 keeps it to send inside a message
    let mut darc_to_send = None;
    if scenario == "darc_in_collective" {
        let st = state
            .downcast_mut::<(Option<Darc<usize>>, UnsafeArray<u64>)>()
            .expect("state");
        let darc = st.0.take();
        if my_pe == 0 {
            darc_to_send = darc;
        }
    }
    world.barrier();
    if my_pe == 0 {
        // let the other PEs reach (and spin in) the collective first
        std::thread::sleep(Duration::from_millis(500));
        match darc_to_send.take() {
            Some(darc) => {
                let request = world.exec_am_pe(1, CarryDarc { darc: darc.clone() });
                drop(darc);
                request.block();
            }
            None => {
                let reply = world.exec_am_pe(1, Echo { from: 0 }).block();
                assert_eq!(reply, 1000, "wrong reply from PE 1");
            }
        }
        println!("PE 0: {scenario}: PE 1 answered while inside the collective");
    }
    collective(world, scenario, state);
    world.barrier();
    println!("PE {my_pe}: single_thread_serve_check {scenario} PASSED");
}

const ALL: &[&str] = &[
    "world_barrier",
    "barrier_handle",
    "alloc_array",
    "alloc_region",
    "subteam_array",
    "darc_new",
    "sum_all",
    "subteam_sum_all",
    "darc_in_collective",
    "into_atomic",
    "array_drop",
    "region_drop",
    "darc_drop",
    "team_destroy",
];

#[lamellar::main]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let scenario = args.get(1).cloned().unwrap_or_else(|| "all".to_string());
    let world = LamellarWorldBuilder::new().build();
    if world.num_pes() < 2 {
        println!("single_thread_serve_check needs at least 2 PEs");
        return;
    }
    // Scenarios that end in a panic on ONE PE, to see the job end instead of hang. The exit status is non-zero and the
    // launcher ends the other PEs: they are not part of `all`.
    match scenario.as_str() {
        "panic_one_pe" => {
            world.barrier();
            if world.my_pe() == 1 {
                panic!("deliberate panic in main on PE 1");
            }
            world.barrier(); // the other PEs wait here for PE 1
            return;
        }
        "panic_in_am" => {
            world.barrier();
            if world.my_pe() == 0 {
                world.exec_am_pe(1, PanicAm {}).block();
            }
            world.barrier();
            return;
        }
        _ => {}
    }
    if scenario == "all" {
        for s in ALL {
            check(&world, s);
        }
    } else {
        check(&world, &scenario);
    }
}
