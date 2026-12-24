use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config;

static ENABLED: AtomicBool = AtomicBool::new(true);

/// Set in [`ASYNC_CONTEXT`] on an executor's worker threads: everything they run is an async task.
const WORKER_THREAD: usize = 1 << (usize::BITS - 1);

thread_local! {
    /// Whether this thread is running async tasks, for the blocking-call warnings (SCHED-WARN1): the
    /// [`WORKER_THREAD`] bit on an executor's worker threads, plus (in the low bits) how many blocking waits that run
    /// queued tasks on this thread (`block_on`, `exec_task`) it is inside. A task polled inside such a wait, and the
    /// future given to `block_on` itself, run in an async context; the waiting thread itself does not.
    static ASYNC_CONTEXT: Cell<usize> = const { Cell::new(0) };
}

/// Mark the calling thread as one of an executor's worker threads (called once, when the thread starts).
pub(crate) fn mark_executor_worker_thread() {
    ASYNC_CONTEXT.with(|c| c.set(c.get() | WORKER_THREAD));
}

/// Held while a thread waits in a call that may run queued tasks on it (`block_on`, `exec_task`): a blocking call made
/// in that time comes from a task (or from the future being blocked on), so it is in an async context.
/// Compiled to nothing with the `disable-runtime-warnings` feature, which is the only reader.
pub(crate) struct RunningTasks(());

impl RunningTasks {
    #[inline(always)]
    pub(crate) fn enter() -> Self {
        #[cfg(not(feature = "disable-runtime-warnings"))]
        ASYNC_CONTEXT.with(|c| c.set(c.get().wrapping_add(1)));
        RunningTasks(())
    }
}

impl Drop for RunningTasks {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(not(feature = "disable-runtime-warnings"))]
        ASYNC_CONTEXT.with(|c| c.set(c.get().wrapping_sub(1)));
    }
}

/// Whether a blocking call on this thread is made from an async context: on an executor worker thread, or inside a
/// task (or `block_on` future) that a blocking wait on a program's own thread is running. The main thread is never
/// reported, as before: the single thread executor runs its tasks there, and reporting it would add warnings (or, with
/// `runtime-warnings-panic`, panics) to programs that run today.
#[inline]
#[cfg_attr(feature = "disable-runtime-warnings", allow(dead_code))]
fn in_async_context() -> bool {
    let v = ASYNC_CONTEXT.with(Cell::get);
    v & WORKER_THREAD != 0 || (v != 0 && std::thread::current().id() != *crate::MAIN_THREAD)
}

pub(crate) enum RuntimeWarning<'a> {
    UnspawnedTask(&'a str),
    DroppedHandle(&'a str),
    BlockingCall(&'a str, &'a str),
    BlockOn,
    // AsyncDeadlockCustom(&'a str),
    BarrierTimeout(f64),
    /// (threads this PE will run, cores in its share of the node: `placement::pe_share`)
    Oversubscribed(usize, usize),
    /// The launcher bound this PE (or another PE of its node) to cores that other PEs share, or to fewer cores than its threads
    /// (PLACE-BIND1). Replaces `Oversubscribed` when it applies.
    LauncherBinding(&'a crate::scheduler::placement::BindingProblem),
    /// An AM's serialized size changed between sizing and encoding (the AM's type name).
    AmSizeChanged(&'a str),
    /// the `FI_PROVIDER` value, which filters out libfabric's `off_coll` provider
    FiProviderWithoutOffColl(&'a str),
    /// A deprecated backend (its `LAMELLAR_BACKEND` name) was started: `libfabric-basic` or `libfabric-safe-basic`.
    #[cfg_attr(
        not(any(
            feature = "enable-libfabric-basic",
            feature = "enable-libfabric-safe-basic"
        )),
        allow(dead_code)
    )]
    DeprecatedBackend(&'a str),
    /// TEAM-DROP-WARN1: the last `LamellarWorld` handle is being dropped while team handles are alive on this PE.
    LiveTeamsAtWorldDrop(&'a LiveTeams),
    /// TEAM-DROP-WARN1: the world's drop has waited this many seconds for the given number of other handles to the world
    /// team (teams, arrays, Darcs, memory regions) to be dropped on this PE.
    WorldDropWaiting(f64, usize),
    /// UCX-LFBW-TD1: (this PE, number of UCX allocation handles still alive at the UCX teardown). Such a handle keeps the
    /// workers, remote keys and, for global allocations, the UCC team past the teardown; its later drop runs on whichever
    /// thread holds it.
    #[cfg_attr(
        not(any(feature = "enable-ucx", feature = "enable-ucx-basic")),
        allow(dead_code)
    )]
    LiveAllocsAtUcxTeardown(usize, usize),
}

/// TEAM-DROP-WARN1: the team handles alive on a PE when its last `LamellarWorld` handle is dropped.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct LiveTeams {
    /// This PE's world PE id.
    pub(crate) my_pe: usize,
    /// Handles to the world team other than the world's own: `world.team()` and its clones, and anything else that keeps
    /// the world's `Arc<LamellarTeam>` (sub-teams are counted in `sub_teams`, not here).
    pub(crate) world_team_handles: usize,
    /// Sub-teams whose handle is still alive: (team id, number of PEs, the team's world PEs).
    pub(crate) sub_teams: Vec<(usize, usize, Vec<usize>)>,
}

impl LiveTeams {
    pub(crate) fn is_empty(&self) -> bool {
        self.world_team_handles == 0 && self.sub_teams.is_empty()
    }
}

/// The text of [`RuntimeWarning::LiveTeamsAtWorldDrop`].
#[cfg_attr(feature = "disable-runtime-warnings", allow(dead_code))]
pub(crate) fn live_teams_text(t: &LiveTeams) -> String {
    let mut what = Vec::new();
    if t.world_team_handles > 0 {
        let n = t.world_team_handles;
        what.push(format!(
            "{n} handle{} to the world team (from `world.team()`)",
            if n == 1 { "" } else { "s" }
        ));
    }
    for (id, n, pes) in &t.sub_teams {
        let mut list = pes
            .iter()
            .take(8)
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        if pes.len() > 8 {
            list.push_str(",...");
        }
        what.push(format!("sub-team {id} ({n} PEs: {list})"));
    }
    format!(
        "[LAMELLAR WARNING][PE {}] The last LamellarWorld handle is being dropped while team handles are still alive on this PE: {}.
                    Dropping the world waits until every team handle is dropped; a handle that is dropped later on this same thread (e.g. at the end of `main`) is never reached, and the program hangs at exit.
                    Drop teams (and arrays, Darcs and memory regions created from them) before the world, e.g. `drop(team); drop(world);`.
                    Set LAMELLAR_TEAM_DROP_WARNING=0 to disable this warning.",
        t.my_pe,
        what.join(", ")
    )
}

/// `LAMELLAR_LAYOUT_WARNING=0` silences the layout warnings (`Oversubscribed`, `LauncherBinding`), for a layout chosen on purpose.
/// Always false with the `disable-runtime-warnings` feature, so nothing is computed for a warning that cannot print.
pub(crate) fn layout_warning_enabled() -> bool {
    if cfg!(feature = "disable-runtime-warnings") || !ENABLED.load(Ordering::Relaxed) {
        return false;
    }
    match std::env::var("LAMELLAR_LAYOUT_WARNING") {
        Ok(v) => crate::env_var::parse_flag(&v).unwrap_or(true),
        Err(_) => true,
    }
}

/// `LAMELLAR_TEAM_DROP_WARNING` (default on), for the TEAM-DROP-WARN1 warnings.
#[cfg_attr(feature = "disable-runtime-warnings", allow(dead_code))]
fn team_drop_warning_enabled() -> bool {
    config().team_drop_warning.unwrap_or(true)
}

/// The text of [`RuntimeWarning::LauncherBinding`].
#[cfg_attr(feature = "disable-runtime-warnings", allow(dead_code))]
pub(crate) fn launcher_binding_text(p: &crate::scheduler::placement::BindingProblem) -> String {
    let cores = crate::scheduler::placement::cores_text(&p.cores);
    let n = p.shared_with;
    let pes = if n == 1 { "PE" } else { "PEs" };
    let what = if p.own {
        let shared = if p.estimated {
            format!(
                "probably shared with other PEs on this node ({} PEs x {} cores is more than the node has)",
                n + 1,
                p.cores.len()
            )
        } else {
            format!("shared with {n} other {pes} on this node")
        };
        match (n > 0, p.too_few) {
            (true, true) => format!(
                "The launcher bound this PE to cores {cores}, {shared}, and fewer than its {} threads.",
                p.threads
            ),
            (true, false) => format!("The launcher bound this PE to cores {cores}, {shared}."),
            _ => format!(
                "The launcher bound this PE to cores {cores}, fewer than its {} threads.",
                p.threads
            ),
        }
    } else {
        format!(
            "The launcher bound a PE on this node to cores {cores}, shared with {n} other {pes}."
        )
    };
    format!("[LAMELLAR WARNING] {what} Lamellar keeps a launcher's binding, so the threads will compete for these cores (barriers and small gets were 4-1000x slower in our tests).
                    Launch with `prterun --bind-to none` (or `srun --cpu-bind=none`) and Lamellar splits the node between the PEs itself, or give each PE its own cores, one per thread: `prterun --map-by ppr:N:node:PE={} --bind-to core`.
                    Set LAMELLAR_LAYOUT_WARNING=0 to disable this warning.", p.threads)
}

impl<'a> RuntimeWarning<'a> {
    pub(crate) fn enable_warnings() {
        ENABLED.store(true, Ordering::Relaxed);
    }
    pub(crate) fn disable_warnings() {
        ENABLED.store(false, Ordering::Relaxed);
    }
    fn print_warning(&self) -> bool {
        if ENABLED.load(Ordering::Relaxed) {
            match self {
                RuntimeWarning::UnspawnedTask(_) => match config().unspawned_task_warning {
                    Some(true) => true,
                    Some(false) => false,
                    None => true,
                },
                RuntimeWarning::DroppedHandle(_) => match config().dropped_unused_handle_warning {
                    Some(true) => true,
                    Some(false) => false,
                    None => true,
                },
                RuntimeWarning::BlockingCall(_, _) | RuntimeWarning::BlockOn => {
                    if in_async_context() {
                        match crate::env_var::blocking_call_warning() {
                            Some(true) => true,
                            Some(false) => false,
                            None => true,
                        }
                    } else {
                        false
                    }
                }
                RuntimeWarning::BarrierTimeout(elapsed) => {
                    elapsed > &config().deadlock_warning_timeout
                }
                RuntimeWarning::LiveTeamsAtWorldDrop(_)
                | RuntimeWarning::LiveAllocsAtUcxTeardown(_, _) => team_drop_warning_enabled(),
                RuntimeWarning::WorldDropWaiting(elapsed, _) => {
                    team_drop_warning_enabled()
                        && config().deadlock_warning_timeout > 0.0
                        && elapsed > &config().deadlock_warning_timeout
                }
                // `LAMELLAR_LAYOUT_WARNING=0` silences it, for a layout that oversubscribes on purpose
                RuntimeWarning::Oversubscribed(_, _) | RuntimeWarning::LauncherBinding(_) => {
                    layout_warning_enabled()
                }
                RuntimeWarning::AmSizeChanged(_)
                | RuntimeWarning::FiProviderWithoutOffColl(_)
                | RuntimeWarning::DeprecatedBackend(_) => true,
            }
        } else {
            false
        }
    }

    #[cfg(feature = "runtime-warnings-panic")]
    fn panic(&self, msg: &str) {
        match self {
            RuntimeWarning::BarrierTimeout(_)
            | RuntimeWarning::Oversubscribed(_, _)
            // like the oversubscription warning: a slow layout, not an error
            | RuntimeWarning::LauncherBinding(_)
            | RuntimeWarning::FiProviderWithoutOffColl(_)
            // a wait that may still end (a handle dropped on another thread), like the barrier timeout
            | RuntimeWarning::WorldDropWaiting(_, _)
            // reported at process teardown, where a panic would only hide it
            | RuntimeWarning::LiveAllocsAtUcxTeardown(_, _)
            // a deprecated backend still works as before in 0.9.x: `runtime-warnings-panic` must not stop it
            | RuntimeWarning::DeprecatedBackend(_) => {}
            _ => panic!("{msg}
                Note this warning causes a panic because you have compiled lamellar with the `runtime-warnings-panic` feature.
                Recompile without this feature to only print warnings, rather than panic.
                To disable runtime warnings completely, recompile lamellar with the `disable-runtime-warnings` feature.
                To view backtrace set RUST_LIB_BACKTRACE=1.
                {}",
                std::backtrace::Backtrace::capture()),
        }
    }

    pub(crate) fn print(self) {
        #[cfg(not(feature = "disable-runtime-warnings"))]
        if self.print_warning() {
            let msg = match self {
                RuntimeWarning::UnspawnedTask(msg) => {
                    format!("[LAMELLAR WARNING] you have called {msg}. 
                    This typically means you forgot to call spawn() on the handle returned from calls such as exec_am_* or various array operations.
                    If this is your intended behavior, set LAMELLAR_UNSPAWNED_TASK_WARNING=0 to disable this warning.")
                }
                RuntimeWarning::DroppedHandle(msg) => {
                    format!("[LAMELLAR WARNING] You are dropping {msg} that has not been 'await'ed, 'spawn()'ed or 'block()'ed on a PE. 
                    This means any work associated with the AM will not be performed. Set LAMELLAR_DROPPED_UNUSED_HANDLE_WARNING=0 to disable this warning.")
                }
                RuntimeWarning::BlockingCall(func, async_func) => {
                    format!("[LAMELLAR WARNING] You are calling {func} from within an async context, this may result in deadlock! 
                    Using '{async_func}' is likely a better choice. Set LAMELLAR_BLOCKING_CALL_WARNING=0 to disable this warning.")
                }
                RuntimeWarning::BlockOn => {
                    "[LAMELLAR WARNING] You are calling block_on from within an async context, this may result in deadlock! 
                    If you have something like: `world.block_on(my_future)` you can simply change to my_future.await.
                    If this is not the case, please file an issue on github. Set LAMELLAR_BLOCKING_CALL_WARNING=0 to disable this warning.".to_string()
                }
                RuntimeWarning::Oversubscribed(threads, cores) => {
                    format!("[LAMELLAR WARNING] This PE will run {threads} threads but its share of the node is only {cores} cores, so threads will compete for cores. 
                    Worker threads poll for work, so this can badly hurt performance. Reduce the thread count (LAMELLAR_THREADS or set_num_threads; LAMELLAR_THREADS=auto uses the PE's share), run fewer PEs per node, or give each PE more cores. 
                    Set LAMELLAR_LAYOUT_WARNING=0 to disable this warning.")
                }
                RuntimeWarning::LauncherBinding(problem) => launcher_binding_text(problem),
                RuntimeWarning::AmSizeChanged(name) => {
                    format!("[LAMELLAR WARNING] The serialized size of active message {name} changed between sizing and encoding it for sending. 
                    This usually means the AM (or data it holds, for example behind a Mutex) is mutated concurrently while it is being sent, or its Serialize impl is not deterministic. 
                    The AM was sent as it serialized at encoding time; this warning is printed once per AM type.")
                }
                RuntimeWarning::FiProviderWithoutOffColl(value) => {
                    format!("[LAMELLAR WARNING] FI_PROVIDER={value:?} filters out libfabric's `off_coll` provider, which `ofi_rxm` opens for Lamellar's collectives; start-up will likely fail (`fi_cq_open` returns -38, InitError(38), or a crash).
                    Add off_coll to the list, e.g. FI_PROVIDER=\"verbs,off_coll\", or use an exclude list that leaves it in, e.g. FI_PROVIDER=\"^psm3\".")
                }
                RuntimeWarning::DeprecatedBackend(name) => {
                    format!("[LAMELLAR WARNING] The `{name}` backend is deprecated since 0.9.2 and will be removed in 0.10: it is slower than `libfabric` on every measured workload. It still works as before for now.
                    Please use the `libfabric` backend instead: LAMELLAR_BACKEND=libfabric (or --lamellae libfabric), built with the `enable-libfabric` feature.")
                }
                RuntimeWarning::LiveTeamsAtWorldDrop(teams) => live_teams_text(teams),
                RuntimeWarning::WorldDropWaiting(elapsed, refs) => {
                    format!("[LAMELLAR WARNING] Dropping the LamellarWorld has waited {elapsed:.0} s for {refs} other handle{} to the world team on this PE: a team (`world.team()`, a sub-team), an array, a Darc or a memory region created from the world is still alive.
                    The world's drop waits until it is dropped. Drop it before the world, or end the thread that holds it.
                    The timeout is LAMELLAR_DEADLOCK_WARNING_TIMEOUT ({} s); set LAMELLAR_TEAM_DROP_WARNING=0 to disable this warning.",
                        if refs == 1 { "" } else { "s" }, config().deadlock_warning_timeout)
                }
                RuntimeWarning::LiveAllocsAtUcxTeardown(pe, n) => {
                    format!("[LAMELLAR WARNING] PE {pe}: {n} UCX allocation handle{} still alive at the UCX teardown: an array, Darc, memory region or other object created from the world outlived it.
                    It keeps UCX workers and remote keys (and, for global allocations, the UCC team) past the teardown, which can crash or hang at exit. Drop such objects before the world.
                    Set LAMELLAR_TEAM_DROP_WARNING=0 to disable this warning.", if n == 1 { "" } else { "s" })
                }
                RuntimeWarning::BarrierTimeout(_) => {
                    format!("[LAMELLAR WARNING][{:?}] You have encountered a barrier timeout. Potential deadlock detected.
                    Barrier is a collective operation requiring all PEs associated with the distributed object to enter the barrier call. 
                    Please refer to https://docs.rs/lamellar/latest/lamellar/index.html?search=barrier for more information.
                    Note that barriers are often called internally for many collective operations, including constructing new LamellarTeams, LamellarArrays, and Darcs, as well as distributed iteration. 
                    You may be seeing this message if you have called barrier within an async context (meaning it was executed on a worker thread).
                    A full list of collective operations is found at https://docs.rs/lamellar/latest/lamellar/index.html?search=collective .
                    The deadlock timeout can be set via the LAMELLAR_DEADLOCK_WARNING_TIMEOUT environment variable, the current timeout is {} seconds, setting this to 0 will disable this warning.",
                        std::thread::current().id(), config().deadlock_warning_timeout)
                }
            };

            #[cfg(feature = "runtime-warnings-panic")]
            self.panic(&msg);
            println!(
                "{msg}
                Note that this warning is informative only, and will not terminate your application.
                To disable runtime warnings completely, recompile lamellar with the `disable-runtime-warnings` feature.
                Alternatively, you can force runtime warnings to cause a panic by recompiling with the  `runtime-warnings-panic` feature.
                To view backtrace set RUST_LIB_BACKTRACE=1.
                {}",
                std::backtrace::Backtrace::capture()
            );
        }
    }
}

#[cfg(all(test, not(feature = "disable-runtime-warnings")))]
mod tests {
    use super::*;

    /// TEAM-DROP-WARN1: the live-team warning names the world team handles and each sub-team with its PEs.
    #[test]
    fn live_teams_text_names_the_handles() {
        let none = LiveTeams::default();
        assert!(none.is_empty());
        let t = LiveTeams {
            my_pe: 3,
            world_team_handles: 2,
            sub_teams: vec![(1, 2, vec![0, 2]), (4, 10, (0..10).collect())],
        };
        assert!(!t.is_empty());
        let text = live_teams_text(&t);
        assert!(
            text.starts_with("[LAMELLAR WARNING][PE 3] The last LamellarWorld handle"),
            "{text}"
        );
        assert!(
            text.contains("2 handles to the world team (from `world.team()`)"),
            "{text}"
        );
        assert!(text.contains("sub-team 1 (2 PEs: 0,2)"), "{text}");
        assert!(
            text.contains("sub-team 4 (10 PEs: 0,1,2,3,4,5,6,7,...)"),
            "{text}"
        );
        assert!(text.contains("LAMELLAR_TEAM_DROP_WARNING=0"), "{text}");
        let one = LiveTeams {
            my_pe: 0,
            world_team_handles: 1,
            sub_teams: Vec::new(),
        };
        assert!(live_teams_text(&one).contains(": 1 handle to the world team"));
    }

    /// SCHED-WARN1: a program's own thread is not an async context; a worker thread, and a thread inside a wait that
    /// runs tasks, are.
    #[test]
    fn async_context_detection() {
        // whichever thread the runtime took as its main thread, the threads spawned here are not it
        let _ = *crate::MAIN_THREAD;
        std::thread::spawn(|| {
            assert!(!in_async_context(), "a plain user thread");
            {
                let _outer = RunningTasks::enter();
                assert!(in_async_context(), "inside a wait that runs tasks");
                {
                    let _inner = RunningTasks::enter();
                    assert!(in_async_context(), "nested");
                }
                assert!(in_async_context(), "still inside the outer wait");
            }
            assert!(!in_async_context(), "after the wait");
            // the guard is released on unwind too
            let _ = std::panic::catch_unwind(|| {
                let _g = RunningTasks::enter();
                panic!("unwind through the guard");
            });
            assert!(!in_async_context(), "after an unwind");
        })
        .join()
        .unwrap();
        std::thread::spawn(|| {
            mark_executor_worker_thread();
            assert!(in_async_context(), "a worker thread");
            let g = RunningTasks::enter();
            drop(g);
            assert!(in_async_context(), "a worker thread, after a wait");
        })
        .join()
        .unwrap();
    }
}
