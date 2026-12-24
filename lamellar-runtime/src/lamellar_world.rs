use crate::darc::Darc;
use crate::warnings::RuntimeWarning;
use crate::{
    active_messaging::*,
    barrier::BarrierHandle,
    config,
    lamellae::{
        Backend, CommInfo, CommProgress, Lamellae, LamellaeInit, LamellaeShutdown, Remote,
        create_lamellae,
    },
    lamellar_arch::LamellarArch,
    lamellar_env::LamellarEnv,
    lamellar_team::{LamellarTeam, LamellarTeamRT},
    memregion::{
        RemoteMemoryRegion,
        handle::{FallibleSharedMemoryRegionHandle, SharedMemoryRegionHandle},
        one_sided::OneSidedMemoryRegion,
    },
    scheduler::{ExecutorType, LamellarTask, Scheduler},
};
// use log::trace;

use tracing::{debug, error, trace};

use futures_util::future::join_all;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

pub(crate) static LAMELLAES: LazyLock<RwLock<HashMap<Backend, Arc<Lamellae>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
pub(crate) static INIT: AtomicBool = AtomicBool::new(false);
pub(crate) static MAIN_THREAD: LazyLock<std::thread::ThreadId> =
    LazyLock::new(|| std::thread::current().id());

/// An abstraction representing all the PE's (processing elements) within a given distributed execution.
///
/// Constructing a LamellarWorld is necessary to perform any remote operations or distributed communications.
///
/// A LamellarWorld instance can launch and await the result of [active messages][ActiveMessaging],
/// can create distributed [memory regions][RemoteMemoryRegion] and [LamellarArrays][array],
/// create [sub teams][LamellarWorld::create_team_from_arch] of PEs, and be used to construct [LamellarTaskGroups][crate::lamellar_task_group::LamellarTaskGroup].
///
/// # Shutdown
///
/// Dropping the last `LamellarWorld` handle on a PE shuts the runtime down collectively. Every object created from the
/// world (arrays, Darcs, memory regions, sub-teams and team handles) must be dropped before it. An object that outlives
/// the world, for example one kept in a `static`, leaked, or owned by a thread that is not joined, keeps the world
/// team alive, and the program does not exit: the PEs wait in the shutdown, with a barrier or world-drop warning after
/// `LAMELLAR_DEADLOCK_WARNING_TIMEOUT` seconds. In 0.9.x this is a known limitation.
#[derive(Debug)]
pub struct LamellarWorld {
    team: ManuallyDrop<Arc<LamellarTeam>>,
    pub(crate) team_rt: ManuallyDrop<Darc<LamellarTeamRT>>,
    _counters: Arc<AMCounters>,
    my_pe: usize,
    num_pes: usize,
    ref_cnt: Arc<AtomicUsize>,
}

impl ActiveMessaging for LamellarWorld {
    type SinglePeAmHandle<R: AmDist> = AmHandle<R>;
    type MultiAmHandle<R: AmDist> = MultiAmHandle<R>;
    type LocalAmHandle<L> = LocalAmHandle<L>;
    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_am_all<F>(&self, am: F) -> Self::MultiAmHandle<F::Output>
    where
        F: RemoteActiveMessage + LamellarAM + Serde + AmDist,
    {
        self.team.exec_am_all(am)
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_am_pe<F>(&self, pe: usize, am: F) -> Self::SinglePeAmHandle<F::Output>
    where
        F: RemoteActiveMessage + LamellarAM + Serde + AmDist,
    {
        assert!(pe < self.num_pes(), "invalid pe: {:?}", pe);
        self.team.exec_am_pe(pe, am)
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn exec_am_local<F>(&self, am: F) -> Self::LocalAmHandle<F::Output>
    where
        F: LamellarActiveMessage + LocalAM + 'static,
    {
        self.team.exec_am_local(am)
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn wait_all(&self) {
        self.team.wait_all();
    }
    //#[tracing::instrument(skip_all, level = "debug")]
    fn await_all(&self) -> impl Future<Output = ()> + Send {
        self.team.await_all()
    }
    //#[tracing::instrument(skip_all, level = "debug")]
    fn barrier(&self) {
        self.team.barrier();
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn async_barrier(&self) -> BarrierHandle {
        self.team.async_barrier()
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn spawn<F>(&self, f: F) -> LamellarTask<F::Output>
    where
        F: Future<Output: Send> + Send + 'static,
    {
        self.team_rt.scheduler.spawn_task(
            f,
            Some(Arc::from([
                self.team_rt.world_counters.clone(),
                self.team_rt.team_counters.clone(),
            ])),
        )
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn block_on<F>(&self, f: F) -> F::Output
    where
        F: Future,
    {
        // trace_span!("block_on").in_scope(||
        self.team_rt.scheduler.block_on(f)
        // )
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn block_on_all<I>(&self, iter: I) -> Vec<<<I as IntoIterator>::Item as Future>::Output>
    where
        I: IntoIterator,
        <I as IntoIterator>::Item: Future + Send + 'static,
        <<I as IntoIterator>::Item as Future>::Output: Send,
    {
        // trace_span!("block_on_all").in_scope(||
        self.team_rt
            .scheduler
            .block_on(join_all(iter.into_iter().map(|task| {
                self.team_rt.scheduler.spawn_task(
                    task,
                    Some(Arc::from([
                        self.team_rt.world_counters.clone(),
                        self.team_rt.team_counters.clone(),
                    ])),
                )
            })))
        // )
    }
}

impl RemoteMemoryRegion for LamellarWorld {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn try_alloc_shared_mem_region<T: Remote>(
        &self,
        size: usize,
    ) -> FallibleSharedMemoryRegionHandle<T> {
        self.team.try_alloc_shared_mem_region::<T>(size)
    }

    unsafe fn try_register_external_shared_mem_region<T: Remote>(
        &self,
        ptr: *mut T,
        len: usize,
    ) -> FallibleSharedMemoryRegionHandle<T> {
        // SAFETY: this fn's contract (the trait's try_register_external_shared_mem_region contract) is forwarded unchanged to the team.
        unsafe {
            self.team
                .try_register_external_shared_mem_region::<T>(ptr, len)
        }
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn alloc_shared_mem_region<T: Remote>(&self, size: usize) -> SharedMemoryRegionHandle<T> {
        self.team.alloc_shared_mem_region::<T>(size)
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn try_alloc_one_sided_mem_region<T: Remote>(
        &self,
        size: usize,
    ) -> Result<OneSidedMemoryRegion<T>, anyhow::Error> {
        self.team.try_alloc_one_sided_mem_region::<T>(size)
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    fn alloc_one_sided_mem_region<T: Remote>(&self, size: usize) -> OneSidedMemoryRegion<T> {
        self.team.alloc_one_sided_mem_region::<T>(size)
    }
}

impl LamellarWorld {
    #[doc(alias("One-sided", "onesided"))]
    /// Returns the id of this PE (roughly equivalent to MPI Rank)
    ///
    /// # One-sided Operation
    /// The result is returned only on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::active_messaging::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let my_pe = world.my_pe();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn my_pe(&self) -> usize {
        self.my_pe
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Returns number of PE's in this execution
    ///
    /// # One-sided Operation
    /// The result is returned only on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::active_messaging::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let num_pes = world.num_pes();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn num_pes(&self) -> usize {
        self.num_pes
    }

    #[doc(alias = "Collective")]
    /// Create a team containing any number of pe's from the world using the provided LamellarArch (layout)
    ///
    /// # Collective Operation
    /// Requires all PEs present within the world to enter the call otherwise deadlock will occur.
    /// Note that this *does* include the PEs that will not exist within the new team.
    ///
    /// # Examples
    ///```
    /// use lamellar::active_messaging::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let num_pes = world.num_pes();
    ///
    /// let even_pes = world.create_team_from_arch(StridedArch::new(
    ///    0,                                      // start pe
    ///    2,                                      // stride
    ///    (num_pes as f64 / 2.0).ceil() as usize, //num_pes in team
    /// )).expect("PE in world team");
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn create_team_from_arch<L>(&self, arch: L) -> Option<Arc<LamellarTeam>>
    where
        L: LamellarArch + std::hash::Hash + 'static,
    {
        LamellarTeam::create_subteam_from_arch(self.team.deref().clone(), arch)
    }

    #[doc(alias("One-sided", "onesided"))]
    //#[tracing::instrument(skip_all, level = "debug")]
    /// Returns the underlying [LamellarTeam] for this world
    /// # Examples
    ///```
    /// use lamellar::active_messaging::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let team = world.team();
    ///```
    pub fn team(&self) -> Arc<LamellarTeam> {
        self.team.deref().clone()
    }

    //#[tracing::instrument(skip_all, level = "debug")]
    #[doc(alias("One-sided", "onesided"))]
    /// Returns number of threads on this PE (including the main thread)
    ///
    /// # One-sided Operation
    /// The result is returned only on the calling PE
    ///
    /// # Examples
    ///```
    /// use lamellar::active_messaging::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new().build();
    /// let num_threads = world.num_threads_per_pe();
    ///```
    pub fn num_threads_per_pe(&self) -> usize {
        self.team.num_threads_per_pe()
    }

    // pub fn flush(&self) {
    //     self.team_rt.flush();
    // }

    #[doc(alias("One-sided", "onesided"))]
    /// Launch and immediately spawn an active message on all PEs, returning a handle to retrieve the results.
    ///
    /// Unlike [`ActiveMessaging::exec_am_all`], the AM is submitted to the work queue immediately —
    /// there is no need to call `.spawn()` on the returned handle.
    ///
    /// # One-sided Operation
    /// The calling PE manages transferring the active message to all remote PEs.
    /// Results are only available on the calling PE.
    ///
    /// # Examples
    ///```
    /// use lamellar::active_messaging::prelude::*;
    ///
    /// #[lamellar::AmData(Debug, Clone)]
    /// struct LamellarWorldSpawnAmAllAm { val: usize }
    ///
    /// #[lamellar::am]
    /// impl LamellarAM for LamellarWorldSpawnAmAllAm {
    ///     async fn exec(self) -> usize { lamellar::current_pe }
    /// }
    ///
    /// let world = lamellar::LamellarWorldBuilder::new().build();
    /// let handle = world.spawn_am_all(LamellarWorldSpawnAmAllAm { val: world.my_pe() });
    /// let results = handle.block();
    ///```
    pub fn spawn_am_all<F>(&self, am: F) -> MultiAmHandle<F::Output>
    where
        F: RemoteActiveMessage + LamellarAM + Serde + AmDist + 'static,
    {
        self.team.spawn_am_all(am)
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Launch and immediately spawn an active message on a specific PE, returning a handle to retrieve the result.
    ///
    /// Unlike [`ActiveMessaging::exec_am_pe`], the AM is submitted to the work queue immediately —
    /// there is no need to call `.spawn()` on the returned handle.
    ///
    /// # One-sided Operation
    /// The calling PE manages transferring the active message to the target PE.
    /// The result is only available on the calling PE.
    ///
    /// # Examples
    ///```
    /// use lamellar::active_messaging::prelude::*;
    ///
    /// #[lamellar::AmData(Debug, Clone)]
    /// struct LamellarWorldSpawnAmPeAm { val: usize }
    ///
    /// #[lamellar::am]
    /// impl LamellarAM for LamellarWorldSpawnAmPeAm {
    ///     async fn exec(self) -> usize { lamellar::current_pe }
    /// }
    ///
    /// let world = lamellar::LamellarWorldBuilder::new().build();
    /// let handle = world.spawn_am_pe(0, LamellarWorldSpawnAmPeAm { val: world.my_pe() });
    /// let result = handle.block();
    ///```
    #[track_caller]
    pub fn spawn_am_pe<F>(&self, pe: usize, am: F) -> AmHandle<F::Output>
    where
        F: RemoteActiveMessage + LamellarAM + Serde + AmDist + 'static,
    {
        assert!(pe < self.num_pes(), "invalid pe: {:?}", pe);
        self.team.spawn_am_pe(pe, am)
    }

    #[doc(alias("One-sided", "onesided"))]
    /// Launch and immediately spawn a local active message on the calling PE, returning a handle to retrieve the result.
    ///
    /// Unlike [`ActiveMessaging::exec_am_local`], the AM is submitted to the work queue immediately —
    /// there is no need to call `.spawn()` on the returned handle.
    ///
    /// # One-sided Operation
    /// The active message executes only on the calling PE; remote PEs are not involved.
    ///
    /// # Examples
    ///```
    /// use lamellar::active_messaging::prelude::*;
    ///
    /// #[lamellar::AmLocalData(Debug, Clone)]
    /// struct LamellarWorldSpawnAmLocalLocalAm { val: usize }
    ///
    /// #[lamellar::local_am]
    /// impl LamellarAM for LamellarWorldSpawnAmLocalLocalAm {
    ///     async fn exec(self) -> usize { self.val * 2 }
    /// }
    ///
    /// let world = lamellar::LamellarWorldBuilder::new().build();
    /// let handle = world.spawn_am_local(LamellarWorldSpawnAmLocalLocalAm { val: 21 });
    /// let result = handle.block();
    /// assert_eq!(result, 42);
    ///```
    pub fn spawn_am_local<F>(&self, am: F) -> LocalAmHandle<F::Output>
    where
        F: LamellarActiveMessage + LocalAM + 'static,
    {
        self.team.spawn_am_local(am)
    }
}

impl LamellarEnv for LamellarWorld {
    fn my_pe(&self) -> usize {
        self.my_pe
    }
    fn num_pes(&self) -> usize {
        self.num_pes
    }
    fn num_threads_per_pe(&self) -> usize {
        self.team.num_threads_per_pe()
    }
    fn world(&self) -> Arc<LamellarTeam> {
        // println!("LamellarWorld world");
        self.team.deref().clone()
    }
    fn team(&self) -> Arc<LamellarTeam> {
        // println!("LamellarWorld team");
        self.team.deref().clone()
    }
}

impl Clone for LamellarWorld {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn clone(&self) -> Self {
        self.ref_cnt.fetch_add(1, Ordering::SeqCst);
        LamellarWorld {
            team: self.team.clone(),
            team_rt: self.team_rt.clone(),
            // teams: self.teams.clone(),
            _counters: self._counters.clone(),
            my_pe: self.my_pe,
            num_pes: self.num_pes,
            ref_cnt: self.ref_cnt.clone(),
        }
    }
}

/// The PE the panic hook reports.
static PANIC_HOOK_PE: AtomicUsize = AtomicUsize::new(0);

/// What a panic needs to shut this process's world down (PANIC-SHUT1): the world's panic flag, and weak handles to its
/// scheduler and lamellae. A process builds at most one world (`build` asserts it), and its sub-teams share these three,
/// so one slot, set once when the world is built, covers every team. The handles are weak, so they never keep the
/// scheduler or the lamellae alive and the world's own teardown is unaffected; once the world is gone `upgrade` fails
/// instead of reaching freed memory.
struct WorldShutdown {
    panic: Arc<AtomicU8>,
    scheduler: std::sync::Weak<Scheduler>,
    lamellae: std::sync::Weak<Lamellae>,
}

static WORLD_SHUTDOWN: std::sync::OnceLock<WorldShutdown> = std::sync::OnceLock::new();

/// How long a panic waits for the backend's part of the shutdown (telling the other PEs, local cleanup) before it ends
/// the process anyway: a network backend may block on a peer that is already gone.
const BACKEND_SHUTDOWN_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Shut the world's runtime down after a panic that ends this process, without blocking on other PEs and without
/// panicking (this runs in the panic hook or during unwinding, where a second panic aborts). Stops the executor, then
/// tells the other PEs (which then end too) and lets the backend clean up locally, on a helper thread that is waited for
/// at most `BACKEND_SHUTDOWN_WAIT`. Returns whether a live world was found. The process must end right after: the
/// handles taken here are leaked rather than dropped, so a last reference is never released on this thread (dropping the
/// scheduler joins its workers, and this may be one of them).
///
/// `stop_executor` false skips the executor step: the panic flag still tells its workers to stop, but this thread
/// neither waits for them nor runs queued tasks (on a thread outside the executor that wait can be unbounded, see
/// `LamellarWorld::drop`).
fn force_shutdown_world(my_pe: usize, stop_executor: bool) -> bool {
    let Some(world) = WORLD_SHUTDOWN.get() else {
        return false;
    };
    // ManuallyDrop: these references are leaked, never released here (see above)
    let (Some(scheduler), Some(lamellae)) = (
        world.scheduler.upgrade().map(ManuallyDrop::new),
        world.lamellae.upgrade().map(ManuallyDrop::new),
    ) else {
        return false;
    };
    println!("[PE {my_pe}] trying to shutdown Lamellar Runtime");
    let first = world
        .panic
        .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok();
    // on this thread: an executor worker that panicked takes itself out of the executor's count
    if stop_executor {
        scheduler.force_shutdown();
    }
    if first {
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let helper = std::thread::Builder::new()
            .name("lamellar_panic_shutdown".into())
            .spawn(move || {
                // a panic in here only ends this helper; the process ends anyway
                PANIC_HOOK_SILENCED.with(|s| s.set(true));
                lamellae.force_shutdown();
                lamellae.force_deinit();
                let _ = done_tx.send(());
            });
        let finished = match helper {
            Ok(_) => done_rx.recv_timeout(BACKEND_SHUTDOWN_WAIT).is_ok(),
            Err(_) => false,
        };
        if !finished {
            println!(
                "[PE {my_pe}] the backend did not finish its shutdown within {BACKEND_SHUTDOWN_WAIT:?}; exiting without it"
            );
        }
    }
    true
}

/// Shut the runtime down (see `force_shutdown_world`) and end the process with status 101.
fn shut_down_and_exit(my_pe: usize, why: &str, hint: bool) -> ! {
    if !force_shutdown_world(my_pe, true) {
        println!("[PE {my_pe}] unable to shutdown Lamellar Runtime gracefully: no live world");
    }
    exit_after_panic(my_pe, why, hint)
}

/// Held by every executor worker thread for its whole run, and by every runtime task nobody awaits (active messages and
/// the runtime's own tasks) for as long as it runs. When a panic unwinds through it on a runtime thread, nothing caught
/// the panic (one caught inside the active message or task never gets here): unwinding out of a worker thread, or out of
/// such a task, which an executor that catches task panics (smol, tokio) would otherwise swallow, leaving whoever waits
/// for the task waiting forever. The PE cannot finish its part of the job, so the runtime is shut down and the process
/// ends with status 101, also with `LAMELLAR_PANIC_ABORT=0`, where the panic hook leaves runtime-thread panics alone
/// because it cannot tell whether they will be caught. On the main thread or a program's own thread (which runs tasks
/// while it waits) it does nothing: the panic goes on to the caller, as before.
pub(crate) struct RuntimeThreadPanicGuard;

impl Drop for RuntimeThreadPanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() && on_runtime_thread() {
            shut_down_and_exit(
                PANIC_HOOK_PE.load(Ordering::SeqCst),
                "a Lamellar runtime thread panicked and nothing caught the panic",
                false,
            );
        }
    }
}

thread_local! {
    static PANIC_HOOK_SILENCED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with the runtime's panic hook (and the hooks it chains to) silent on this thread, for a panic the runtime
/// raises on purpose and catches itself. A hook the program installed after the world was built is not affected.
#[cfg_attr(
    not(all(feature = "tokio-executor", debug_assertions)),
    allow(dead_code)
)]
pub(crate) fn silence_panic_hook<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            PANIC_HOOK_SILENCED.with(|s| s.set(self.0));
        }
    }
    let _reset = Reset(PANIC_HOOK_SILENCED.with(|s| s.replace(true)));
    f()
}

/// Install the runtime's panic hook, once per process (H-17). It chains: the hook that was installed before it (the
/// standard one, or the program's own) still runs, first, and then the runtime shuts itself down.
fn install_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let orig_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            // a panic the runtime raises on purpose and catches itself (see `silence_panic_hook`) is not reported
            if PANIC_HOOK_SILENCED.with(std::cell::Cell::get) {
                return;
            }
            // invoke the previous handler, then the runtime's own
            orig_hook(panic_info);
            runtime_panic_hook(panic_info);
        }));
    });
}

/// The runtime's part of the panic hook: report the panic with the PE and, with `LAMELLAR_PANIC_ABORT` on, shut the
/// runtime down and end the process when the panic is on a runtime thread.
fn runtime_panic_hook(panic_info: &std::panic::PanicHookInfo<'_>) {
    let my_pe = PANIC_HOOK_PE.load(Ordering::SeqCst);
    println!(
        "!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-! Lamellar Runtime Panic !-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!"
    );
    error!(
        "!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-! Lamellar Runtime Panic !-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!-!"
    );
    let backtrace = std::backtrace::Backtrace::capture();
    println!("[PE {my_pe}] {panic_info}");
    println!("{backtrace:#?}");

    // A panic on the main thread or a program's own thread may still be caught (`catch_unwind`, or a `JoinHandle`), so
    // the hook must not shut the runtime down: a program that catches it carries on with a working runtime. Whether
    // it was caught shows only later, when unwinding drops a `LamellarWorld` handle (see `LamellarWorld::drop`).
    if !on_runtime_thread() {
        return;
    }
    // A panic on a thread the runtime owns (an executor worker, where active messages run): with LAMELLAR_PANIC_ABORT on
    // (the default) the PE ends now, so the launcher ends the job. With it off the panic may still be caught inside the
    // active message or task; one that is not ends the process when it unwinds out of the worker thread
    // (`RuntimeThreadPanicGuard`).
    if crate::env_var::panic_abort() {
        shut_down_and_exit(my_pe, "a Lamellar runtime thread panicked", true);
    }
}

/// Ends the process after a panic that left the world unusable (see `LAMELLAR_PANIC_ABORT`): status 101, the code a Rust
/// program that panics in `main` exits with, after flushing what this PE printed. The launcher ends the other PEs. Only
/// the first caller exits; another thread that gets here meanwhile (a second panic) waits for the exit, as concurrent
/// calls to `exit` are not safe.
fn exit_after_panic(my_pe: usize, why: &str, hint: bool) -> ! {
    use std::io::Write;
    static EXITING: AtomicBool = AtomicBool::new(false);
    if EXITING.swap(true, Ordering::SeqCst) {
        loop {
            std::thread::park();
        }
    }
    if hint {
        println!(
            "[PE {my_pe}] exiting: {why} (set LAMELLAR_PANIC_ABORT=0 to keep running and shut down collectively instead)"
        );
    } else {
        println!("[PE {my_pe}] exiting: {why}");
    }
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(101)
}

/// BE-SCHED1: a panic is unwinding out of a `block_on` whose future is still live (see `scheduler::block_on`), so the
/// unwind must not go on. With a live world, take the panic shutdown (set the panic flag, tell the other PEs, bounded
/// local cleanup) and exit with 101; this never returns. The executor step runs only on an executor worker (where it just
/// takes the worker out of the count): on the main thread or a program's own thread it would wait for the workers and
/// run queued tasks on this thread (`single_thread`'s queue may never drain), so it is skipped there; the flag still stops
/// the workers. Returns only when there is no live world (none built yet, or already gone), and then the caller aborts.
/// Runs during unwinding: never panics on purpose.
pub(crate) fn exit_with_live_block_on(why: &str) {
    let my_pe = PANIC_HOOK_PE.load(Ordering::SeqCst);
    if force_shutdown_world(my_pe, on_runtime_thread()) {
        exit_after_panic(my_pe, why, false)
    }
}

/// Whether the current thread is one the runtime itself created (an executor's worker): nobody can catch a panic on it, so
/// the process cannot continue after one.
fn on_runtime_thread() -> bool {
    std::thread::current().name().is_some_and(|name| {
        matches!(name, "worker_thread" | "lamellar_worker")
            || name.starts_with("tokio-runtime-worker")
    })
}

impl Drop for LamellarWorld {
    //#[tracing::instrument(skip_all, level = "debug")]
    fn drop(&mut self) {
        trace!(target: "drop", "begin drop LamellarWorld");
        // The last world handle dropped while a panic unwinds: the panic was not caught inside the scope that owned
        // the world (e.g. it is leaving `main`). This is where an uncaught panic on the main thread or a program's own
        // thread becomes visible; the panic hook cannot tell (see `runtime_panic_hook`). The PEs may be at different
        // points, so no collective step can finish: leave at once (LAMELLAR_PANIC_ABORT, default on), and the launcher
        // ends the job; with it off, skip the collective teardown and let the process end after the unwinding.
        // Dropping a clone that is not the last one (e.g. owned by a thread that panics and is joined) does not count,
        // as in 0.9.0: the program may handle that panic. A world that unwinding never drops (a static, a leaked
        // value) never sees the panic.
        // (The runtime is not force-shut-down here: on a thread outside the executor that would wait for every worker to
        // stop, and a worker busy in a long active message never does. The launcher ends the other PEs.)
        let cnt = self.ref_cnt.fetch_sub(1, Ordering::SeqCst);
        if cnt == 1 && std::thread::panicking() {
            if crate::env_var::panic_abort() {
                exit_after_panic(self.my_pe, "the program panicked", true);
            }
            debug!("LamellarWorld dropped while unwinding: collective teardown skipped");
        } else if cnt == 1 {
            debug!("Dropping LamellarWorld");
            // TEAM-DROP-WARN1: a team handle still alive here keeps the world team's Darc, which the teardown below
            // waits for (`into_inner`); say so before any collective step, which may then never finish.
            if self.team.panic.load(Ordering::SeqCst) == 0 {
                let teams = self.live_teams();
                if !teams.is_empty() {
                    RuntimeWarning::LiveTeamsAtWorldDrop(&teams).print();
                }
            }
            if self.team.panic.load(Ordering::SeqCst) < 2 {
                self.team.barrier();
                self.team.wait_all();
                self.team.barrier();
            }

            let scheduler = self.team_rt.scheduler.clone();
            // SAFETY: This is safe because we are dropping the user facing team handle
            // and not accessing it again in the drop method.
            unsafe { ManuallyDrop::drop(&mut self.team) };
            // SAFETY: `drop` runs once, and `self.team_rt` is not touched again after this take (a ManuallyDrop field is
            // not dropped automatically), so the Darc is moved out exactly once.
            let team_rt = unsafe { ManuallyDrop::take(&mut self.team_rt) };
            // TEAM-DROP-WARN1: `into_inner` waits (without a message) until this is the only handle to the world team's
            // Darc on this PE; wait for that here first, with a warning after LAMELLAR_DEADLOCK_WARNING_TIMEOUT seconds.
            // Same condition and the same polling as `into_inner`'s own wait, so the teardown itself is unchanged.
            if team_rt.local_handles() > 1 {
                scheduler.block_on(wait_for_world_team_handles(&team_rt));
            }
            let team = scheduler.block_on(team_rt.into_inner());
            team.destroy();
            // let self.team_rt.destroy();

            for (backend, lamellae) in LAMELLAES.write().drain() {
                trace!("finalizing lamellae for backend: {:?}", backend);
                lamellae.comm().barrier();
            }

            // the lamellae (which hold the other references to the PMI session) are gone: close the world's own
            #[cfg(feature = "pmi")]
            crate::pmi_session::release();

            // LAMELLAES.write().clear();
            debug!("LamellarWorld dropped");
        } else {
            // SAFETY: `drop` runs once and `self.team` is not used afterwards, so this handle is dropped exactly once.
            // Other LamellarWorld clones hold their own handles, so the team itself stays alive.
            unsafe { ManuallyDrop::drop(&mut self.team) };
            // SAFETY: as above, for this clone's `team_rt` Darc handle.
            unsafe { ManuallyDrop::drop(&mut self.team_rt) };
        }

        // #[cfg(feature = "enable-prof")]
        // lamellar_prof::fini_prof!();
        trace!(target: "drop", "end drop LamellarWorld");
    }
}

impl LamellarWorld {
    /// TEAM-DROP-WARN1: the team handles alive on this PE besides the world's own (called by the last world handle).
    fn live_teams(&self) -> crate::warnings::LiveTeams {
        let mut sub_teams = Vec::new();
        self.team_rt.live_sub_teams(&mut sub_teams);
        // each live sub-team handle holds one clone of the world's `Arc<LamellarTeam>` (`LamellarTeam::world`)
        let world_team_handles = Arc::strong_count(&self.team)
            .saturating_sub(1)
            .saturating_sub(sub_teams.len());
        crate::warnings::LiveTeams {
            my_pe: self.my_pe,
            world_team_handles,
            sub_teams,
        }
    }
}

/// TEAM-DROP-WARN1: wait until `team_rt` is the only handle to the world team's Darc on this PE, as `Darc::into_inner`
/// does, printing [`RuntimeWarning::WorldDropWaiting`] once the wait passes LAMELLAR_DEADLOCK_WARNING_TIMEOUT.
async fn wait_for_world_team_handles(team_rt: &Darc<LamellarTeamRT>) {
    let start = std::time::Instant::now();
    let mut warned = false;
    while team_rt.local_handles() > 1 {
        if !warned {
            let elapsed = start.elapsed().as_secs_f64();
            if config().deadlock_warning_timeout > 0.0
                && elapsed > config().deadlock_warning_timeout
            {
                warned = true;
                RuntimeWarning::WorldDropWaiting(elapsed, team_rt.local_handles() - 1).print();
            }
        }
        crate::utils::yield_now().await;
    }
}

/// Whether `backend` talks to the process manager through a PMI client of its own, so Lamellar must not open a PMI session beside it.
/// That is ROFI built without `rofi-pmix`: its bundled `simple_pmi.c` is a PMI-1 client.
#[allow(unused_variables)]
fn backend_has_own_pmi(backend: &Backend) -> bool {
    #[cfg(all(feature = "enable-rofi-c", not(feature = "rofi-pmix")))]
    {
        matches!(backend, Backend::RofiC)
    }
    #[cfg(not(all(feature = "enable-rofi-c", not(feature = "rofi-pmix"))))]
    {
        false
    }
}

/// The `LAMELLAR_BACKEND` name of `backend` if it opens a libfabric endpoint (the libfabric backends and rofi_c).
#[cfg(all(
    any(feature = "enable-ucx-basic", feature = "enable-ucx"),
    any(
        feature = "enable-libfabric-safe-basic",
        feature = "enable-libfabric-basic",
        feature = "enable-libfabric",
        feature = "enable-rofi-c"
    )
))]
// the deprecated libfabric-basic / libfabric-safe-basic still start until 0.10
#[allow(deprecated)]
fn libfabric_family_backend(backend: &Backend) -> Option<&'static str> {
    match backend {
        #[cfg(feature = "enable-rofi-c")]
        Backend::RofiC => Some("rofi_c"),
        #[cfg(feature = "enable-libfabric-basic")]
        Backend::LibfabricBasic => Some("libfabric-basic"),
        #[cfg(feature = "enable-libfabric")]
        Backend::Libfabric => Some("libfabric"),
        #[cfg(feature = "enable-libfabric-safe-basic")]
        Backend::LibfabricSafeBasic => Some("libfabric-safe-basic"),
        _ => None,
    }
}

/// An implementation of the Builder design pattern, used to construct an instance of a LamellarWorld.
///
/// Allows for customizing the way the world is built.
///
/// Currently this includes being able to specify the lamellae [Backend][crate::Backend] and workpool scheduler type.
///
/// # Examples
///
///```
/// use lamellar::{LamellarWorldBuilder,Backend,ExecutorType};
/// // can also use and of the module preludes
/// // use lamellar::active_messaging::prelude::*;
/// // use lamellar::array::prelude::*;
/// // use lamellar::darc::prelude::*;
/// // use lamellar::memregion::prelude::*;
///
/// let world = LamellarWorldBuilder::new()
///                             .with_lamellae(Backend::Local)
///                             .with_executor(ExecutorType::LamellarWorkStealing)
///                             .build();
///```
#[derive(Debug)]
pub struct LamellarWorldBuilder {
    primary_lamellae: Backend,
    // secondary_lamellae: HashSet<Backend>,
    executor: ExecutorType,
    executor_source: ExecutorSource,
    /// `set_num_threads`; `None` leaves the count to `LAMELLAR_THREADS` (decided in `build`, once the PE is placed)
    num_threads: Option<usize>,
    overrides: crate::env_var::Overrides,
}

/// Who chose the builder's executor: for the deprecation warning of the tokio executor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "tokio-executor"), allow(dead_code))]
enum ExecutorSource {
    /// nobody: the compiled-in default (tokio when the `tokio-executor` feature is on)
    Default,
    /// `LAMELLAR_EXECUTOR`
    Env,
    /// `with_executor`
    Builder,
}

/// One-time `[LAMELLAR WARNING]` when the deprecated tokio executor is selected by `LAMELLAR_EXECUTOR` or by the
/// feature's default. Choosing it in code (`with_executor`) already gets the compiler's deprecation warning.
#[cfg(feature = "tokio-executor")]
fn warn_tokio_executor(source: ExecutorSource) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let why = match source {
        ExecutorSource::Env => "LAMELLAR_EXECUTOR=tokio selects the tokio executor",
        ExecutorSource::Default => {
            "the `tokio-executor` feature makes tokio the default executor, and no executor was chosen"
        }
        ExecutorSource::Builder => return,
    };
    WARNED.call_once(|| {
        eprintln!(
            "[LAMELLAR WARNING]: {why}. The tokio executor is deprecated and will be removed in 0.10 unless a user needs it. Please set LAMELLAR_EXECUTOR=lamellar (the default without the feature); from a tokio application, `.await` Lamellar handles and make blocking calls from `spawn_blocking`."
        );
    });
}

impl LamellarWorldBuilder {
    #[doc(alias = "Collective")]
    /// Construct a new lamellar world builder
    ///
    /// # Collective Operation
    /// While simply calling `new` is not collective by itself (i.e. there is no internal barrier that would deadlock,
    /// as the remote fabric is not initiated until after a call to `build`), it is necessary that the same
    /// parameters are used by all PEs that will exist in the world.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::{LamellarWorldBuilder,Backend,ExecutorType};
    /// // can also use and of the module preludes
    /// // use lamellar::active_messaging::prelude::*;
    /// // use lamellar::array::prelude::*;
    /// // use lamellar::darc::prelude::*;
    /// // use lamellar::memregion::prelude::*;
    ///
    /// let world = LamellarWorldBuilder::new()
    ///                             .with_lamellae(Backend::Local)
    ///                             .with_executor(ExecutorType::LamellarWorkStealing)
    ///                             .build();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn new() -> LamellarWorldBuilder {
        // simple_logger::init().unwrap();
        // trace!("New world builder");
        let executor = match config().executor.as_str() {
            "tokio" => {
                #[cfg(not(feature = "tokio-executor"))]
                {
                    panic!(
                        "[LAMELLAR WARNING]: tokio-executor selected but it is not enabled, either recompile lamellar with --features tokio-executor, or set LAMELLAR_EXECUTOR to one of 'lamellar' or 'smol'"
                    );
                }
                #[cfg(feature = "tokio-executor")]
                #[allow(deprecated)]
                ExecutorType::Tokio
            }
            "smol" => ExecutorType::Smol,
            "async_std" => {
                eprintln!(
                    "[LAMELLAR WARNING]: the 'async_std' executor name is deprecated, please set LAMELLAR_EXECUTOR to 'smol' (selecting the smol executor)."
                );
                ExecutorType::Smol
            }
            "lamellar" => ExecutorType::LamellarWorkStealing,
            // deprecated, removed in 0.10 (SCHEDULER-REVIEW 14 Dec)
            #[allow(deprecated)]
            name @ ("lamellar2" | "lamellar3") => {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    eprintln!(
                        "[LAMELLAR WARNING]: LAMELLAR_EXECUTOR={name} selects a deprecated executor: it is experimental, unmaintained and slower than 'lamellar' in most configurations, and will be removed in 0.10. Please set LAMELLAR_EXECUTOR to 'lamellar'."
                    );
                });
                if name == "lamellar2" {
                    ExecutorType::LamellarWorkStealing2
                } else {
                    ExecutorType::LamellarWorkStealing3
                }
            }
            "single_thread" => ExecutorType::SingleThread,
            _ => panic!(
                "[LAMELLAR WARNING]: unexpected executor type, please set LAMELLAR_EXECUTOR to one of the following 'lamellar', 'single_thread', 'smol', or (if tokio-executor feature is enabled) 'tokio'."
            ),
        };

        // `LAMELLAR_THREADS` (a count, `auto` or unset) is applied in `build`, once the PE is placed
        let num_threads = None;
        let executor_source = if std::env::var_os("LAMELLAR_EXECUTOR").is_some() {
            ExecutorSource::Env
        } else {
            ExecutorSource::Default
        };
        LamellarWorldBuilder {
            primary_lamellae: Default::default(),
            // secondary_lamellae: HashSet::new(),
            executor,
            executor_source,
            num_threads,
            overrides: Default::default(),
        }
    }

    #[doc(alias = "Collective")]
    /// Specify the lamellae backend to use for this execution
    ///
    /// # Collective Operation
    /// While simply calling `with_lamellae` is not collective by itself (i.e. there is no internal barrier that would deadlock,
    /// as the remote fabric is not initiated until after a call to `build`), it is necessary that the same
    /// parameters are used by all PEs that will exist in the world.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::{LamellarWorldBuilder,Backend};
    ///
    /// let builder = LamellarWorldBuilder::new()
    ///                             .with_lamellae(Backend::Local);
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn with_lamellae(mut self, lamellae: Backend) -> LamellarWorldBuilder {
        self.primary_lamellae = lamellae;
        self
    }

    // pub fn add_lamellae(mut self, lamellae: Backend) -> LamellarWorldBuilder {
    //     self.secondary_lamellae.insert(lamellae);
    //     self
    // }

    #[doc(alias = "Collective")]
    /// Specify the executor to use for this execution
    ///
    /// # Collective Operation
    /// While simply calling `with_executor` is not collective by itself (i.e. there is no internal barrier that would deadlock,
    /// as the remote fabric is not initiated until after a call to `build`), it is necessary that the same
    /// parameters are used by all PEs that will exist in the world.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::{LamellarWorldBuilder,ExecutorType};
    ///
    /// let builder = LamellarWorldBuilder::new()
    ///                             .with_executor(ExecutorType::LamellarWorkStealing);
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn with_executor(mut self, sched: ExecutorType) -> LamellarWorldBuilder {
        self.executor = sched;
        self.executor_source = ExecutorSource::Builder;
        self
    }

    #[doc(alias = "One-sided")]
    /// Specify the number of threads per PE to use for this execution (the Main thread is included in this count)
    ///
    /// With the default work stealing executor, a count of 1 runs the single thread executor (the main thread only).
    /// There is then no worker thread: active messages sent to this PE, and the tasks it spawns, run only while the main
    /// thread is inside a blocking call (`block()`, `block_on`, `wait_all`, `barrier`, ...).
    ///
    /// # Onesided Operation
    /// While calling `with_num_workers` is onesided and will not cause any issues if different PEs use different numbers of
    /// workers(threads), performance is likely to be inconsistent from PE to PE depending on the number of threads
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::{LamellarWorldBuilder,ExecutorType};
    ///
    /// let builder = LamellarWorldBuilder::new()
    ///                             .set_num_threads(10);
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn set_num_threads(mut self, num_threads: usize) -> LamellarWorldBuilder {
        self.num_threads = Some(num_threads);
        self
    }

    #[doc(alias = "Collective")]
    /// Specify the size in bytes of the RDMA-able memory pool each PE reserves, instead of `LAMELLAR_HEAP_SIZE` (which
    /// this overrides)
    ///
    /// # Collective Operation
    /// All PEs must use the same size.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::LamellarWorldBuilder;
    ///
    /// let builder = LamellarWorldBuilder::new()
    ///                             .with_heap_size(1 << 30);
    ///```
    pub fn with_heap_size(mut self, bytes: usize) -> LamellarWorldBuilder {
        self.overrides.heap_size = Some(bytes);
        self
    }

    #[doc(alias = "One-sided")]
    /// Choose whether the runtime warns about blocking calls made from worker threads, instead of
    /// `LAMELLAR_BLOCKING_CALL_WARNING` (which this overrides)
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::LamellarWorldBuilder;
    ///
    /// let builder = LamellarWorldBuilder::new()
    ///                             .with_blocking_call_warning(false);
    ///```
    pub fn with_blocking_call_warning(mut self, warn: bool) -> LamellarWorldBuilder {
        self.overrides.blocking_call_warning = Some(warn);
        self
    }

    #[doc(alias = "Collective")]
    /// Choose whether the `shmem` backend may register caller memory (such as the program's `.data`/`.bss`) as remotely
    /// accessible, instead of `LAMELLAR_SHMEM_EXTERNAL` (which this overrides). This remaps that memory onto shared
    /// memory, so it is off unless asked for.
    ///
    /// # Collective Operation
    /// All PEs must use the same value.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::LamellarWorldBuilder;
    ///
    /// let builder = LamellarWorldBuilder::new()
    ///                             .with_shmem_external(true);
    ///```
    pub fn with_shmem_external(mut self, enabled: bool) -> LamellarWorldBuilder {
        self.overrides.shmem_external = Some(enabled);
        self
    }

    #[doc(alias = "Collective")]
    /// Shrink the UCX backend's per-worker receive queues and send-buffer pools, instead of `LAMELLAR_UCX_LOW_MEMORY`
    /// (which this overrides). By default each UCX worker (up to four per PE, see `LAMELLAR_UCX_WORKERS`) holds about
    /// 130 MB of receive and send buffers on InfiniBand; with this option about 20 MB. Lamellar uses UCX for RMA and
    /// atomics only, which do not use those buffers. `UCX_*` variables set in the environment keep their values. No
    /// effect on other backends.
    ///
    /// # Collective Operation
    /// All PEs must use the same value.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::LamellarWorldBuilder;
    ///
    /// let builder = LamellarWorldBuilder::new()
    ///                             .with_ucx_low_memory(true);
    ///```
    pub fn with_ucx_low_memory(mut self, enabled: bool) -> LamellarWorldBuilder {
        self.overrides.ucx_low_memory = Some(enabled);
        self
    }

    #[doc(alias = "Collective")]
    /// Set how the libfabric backend stages a get into an unregistered destination (such as a `Vec`) that is larger
    /// than `LAMELLAR_RDMA_STAGING_MAX` (default 16 MiB), instead of `LAMELLAR_RDMA_STAGING_PIECE` and
    /// `LAMELLAR_RDMA_STAGING_WINDOW` (which this overrides): pooled pieces of at most `piece_bytes` bytes (capped at
    /// `LAMELLAR_RDMA_STAGING_MAX`), `in_flight` of them (at least 1) in flight per get. Gets up to
    /// `LAMELLAR_RDMA_STAGING_MAX`, gets into registered memory and the other backends are not affected. The defaults
    /// (16 MiB pieces, 2 in flight) are best for one large `get_into_buffer` at a time; many large `get_buffer` calls
    /// from few PEs may run faster with 4 MiB pieces and 4 in flight (see the runtime's environment-variable
    /// documentation).
    ///
    /// # Collective Operation
    /// Need not be the same on every PE, but usually is.
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::LamellarWorldBuilder;
    ///
    /// let builder = LamellarWorldBuilder::new()
    ///                             .with_rdma_staging_pieces(8 << 20, 4);
    ///```
    pub fn with_rdma_staging_pieces(
        mut self,
        piece_bytes: usize,
        in_flight: usize,
    ) -> LamellarWorldBuilder {
        self.overrides.rdma_staging_pieces = Some((piece_bytes, in_flight));
        self
    }

    #[doc(alias = "Collective")]
    /// Instantiate a LamellarWorld object
    ///
    /// # Collective Operation
    /// Requires all PEs that will be in the world to enter the call otherwise deadlock will occur (i.e. internal barriers are called)
    ///
    /// # Examples
    ///
    ///```
    /// use lamellar::{LamellarWorldBuilder,Backend,ExecutorType};
    ///
    /// let world = LamellarWorldBuilder::new()
    ///                             .with_lamellae(Backend::Local)
    ///                             .with_executor(ExecutorType::LamellarWorkStealing)
    ///                             .build();
    ///```
    //#[tracing::instrument(skip_all, level = "debug")]
    pub fn build(self) -> LamellarWorld {
        // let mut timer = std::time::Instant::now();
        assert!(
            !INIT.fetch_or(true, Ordering::SeqCst),
            "ERROR: Building more than one world is not allowed, you may want to consider cloning or creating a reference to first instance"
        );
        // let teams = Arc::new(RwLock::new(HashMap::new()));
        // println!("{:?}: INIT", timer.elapsed());

        assert!(std::thread::current().id() == *MAIN_THREAD);

        crate::env_var::set_overrides(self.overrides);
        // the count placement sizes a PE's share with until the real one is known: an explicit one, else the machine's cores
        // (`LAMELLAR_THREADS=auto` reads as those until the PE is placed)
        let provisional_threads = self.num_threads.unwrap_or(config().threads);
        crate::env_var::set_threads(provisional_threads);

        // timer = std::time::Instant::now();
        #[cfg(feature = "tokio-executor")]
        #[allow(deprecated)]
        if matches!(self.executor, ExecutorType::Tokio) {
            warn_tokio_executor(self.executor_source);
        }
        let single_node = matches!(
            self.primary_lamellae,
            Backend::Local | Backend::ShmemDistEmu | Backend::Shmem
        );
        // UCX-LF-COEXIST1: UCX's load-time memory hooks break libfabric's MR cache; say what to set before anything starts
        #[cfg(all(
            any(feature = "enable-ucx-basic", feature = "enable-ucx"),
            any(
                feature = "enable-libfabric-safe-basic",
                feature = "enable-libfabric-basic",
                feature = "enable-libfabric",
                feature = "enable-rofi-c"
            )
        ))]
        if let Some(name) = libfabric_family_backend(&self.primary_lamellae) {
            crate::lamellae::comm::ofi_mr_cache::check_ucx_hooks_before_start(name);
        }
        // the launcher's binding, before placement changes it (the launcher-binding warning compares with it)
        let _ = crate::scheduler::placement::launcher_allowed_cores();
        if !single_node {
            // ask the process manager which PEs share this node, once, for every network backend: the executor threads of
            // co-located PEs must not all pin to the same cores, and no backend should have to remember to say so
            // A backend with a PMI client of its own (ROFI built without `rofi-pmix` speaks PMI-1 itself) must not share the process's
            // PMI connection with a session of ours: two clients on one connection break each other. It, and a session the process
            // manager refuses, get the node's PEs from the environment `srun` set up instead.
            let pmi_rank = if backend_has_own_pmi(&self.primary_lamellae) {
                None
            } else {
                crate::scheduler::placement::record_node_pes_from_pmi()
            }
            .or_else(crate::scheduler::placement::record_node_pes_from_slurm);
            // place the process on its share of the node now, before the backend allocates and registers anything: memory is
            // first touched where the thread runs, and the threads the fabric starts inherit the mask. (The process manager's own
            // threads, started by the PMI session above, are included: every thread that exists is rebound.)
            if let Some(pe) = pmi_rank {
                crate::scheduler::placement::bind_existing_threads_to_share(pe);
            }
        }
        // (the thread count is not known yet when it is the default; the builder does not use it)
        let mut lamellae_builder = create_lamellae(self.primary_lamellae, provisional_threads);
        trace!("lamellae created");
        // println!("{:?}: init_lamellae", timer.elapsed());

        // timer = std::time::Instant::now();
        let (my_pe, num_pes) = lamellae_builder.init_fabric();
        if single_node {
            // the single-node backends keep every PE on this node, and have no network adapter to be placed near
            crate::scheduler::placement::record_node_pes((0..num_pes).collect());
            crate::scheduler::placement::record_single_node_backend();
            // they only learn which PE they are here, so they are placed after their fabric exists
            crate::scheduler::placement::bind_existing_threads_to_share(my_pe);
        }
        trace!("lamellae fabric initited");

        // The thread count, now that the PE is placed (PERF-TUNE1 B1): `set_num_threads`, then an explicit `LAMELLAR_THREADS`, as
        // given; `LAMELLAR_THREADS=auto` the cores of this PE's share (8 PEs on a 64-core node: 8 each, not 64; a PE alone on its
        // node still gets its whole share); unset the machine's cores, as before (unless `AUTO_THREADS_BY_DEFAULT`). Helper
        // threads are not counted: none of them polls, see `placement::share_from`.
        let share = crate::scheduler::placement::pe_share(my_pe);
        let request = crate::env_var::threads_request();
        let (num_threads, requested) = crate::scheduler::placement::decide_threads(
            self.num_threads,
            request,
            provisional_threads,
            share,
        );
        crate::env_var::set_threads(num_threads);
        let first_on_node = crate::scheduler::placement::node_rank(my_pe) == 0;
        if self.num_threads.is_none()
            && request == crate::env_var::ThreadsRequest::Auto
            && share.1 != crate::scheduler::placement::ShareSource::Placement
            && first_on_node
        {
            eprintln!(
                "[LAMELLAR INFO] LAMELLAR_THREADS=auto: placement could not tell this PE's share of the node (the PEs sharing it are unknown and the launcher did not bind them), so each PE runs {num_threads} threads, the machine's cores. Bind the PEs in the launcher, or set LAMELLAR_THREADS to a count."
            );
        }
        // The work stealing executor always adds a worker thread to the main thread, so a request for a single
        // thread would run two busy threads on one core. Use the single thread executor for that case instead.
        let executor = match self.executor {
            ExecutorType::LamellarWorkStealing if num_threads == 1 => ExecutorType::SingleThread,
            executor => executor,
        };
        let max_num_threads = Scheduler::max_threads(&executor, num_threads);
        crate::scheduler::placement::report_thread_count(
            my_pe,
            requested,
            num_threads,
            max_num_threads,
            share,
        );
        // against the cores this PE was given, not the machine's (the machine's are shared with the node's other PEs); when
        // placement gave no share, against the cores the process may run on after binding. Once per node.
        let cores = match share.1 {
            crate::scheduler::placement::ShareSource::Placement => share.0,
            _ => crate::scheduler::placement::allowed_core_count(),
        };
        // A launcher binding that other PEs of the node share, or that is smaller than the thread count (PLACE-BIND1), gets its own
        // warning instead: fewer threads is the wrong advice there. Only the node's first PE looks (it reads the node's process
        // table), and only when the layout warnings are on.
        let binding_problem = if first_on_node && crate::warnings::layout_warning_enabled() {
            crate::scheduler::placement::launcher_binding_problem(my_pe, max_num_threads)
        } else {
            None
        };
        if let Some(problem) = &binding_problem {
            RuntimeWarning::LauncherBinding(problem).print();
        } else if first_on_node && cores > 0 && max_num_threads > cores {
            RuntimeWarning::Oversubscribed(max_num_threads, cores).print();
        }
        // println!("{:?}: init_fabric", timer.elapsed());

        // timer = std::time::Instant::now();

        // we delay building the scheduler until we know the number of PEs (which is used for message aggregation)
        // this could be lazyily provided but this is easy enough to do here
        // before the executor starts its threads, so a panic on one of them already reaches the hook
        PANIC_HOOK_PE.store(my_pe, Ordering::SeqCst);
        install_panic_hook();
        let panic = Arc::new(AtomicU8::new(0));
        let sched_new = Arc::new(Scheduler::create_scheduler(
            executor,
            num_pes,
            my_pe,
            num_threads,
            panic.clone(),
            self.primary_lamellae,
        ));
        trace!("scheduler created");
        // println!(
        //     " create_scheduler  cnt {:?}",
        //     // timer.elapsed(),
        //     Arc::strong_count(&sched_new)
        // );

        // timer = std::time::Instant::now();
        let lamellae = lamellae_builder.init_lamellae(sched_new.clone());
        sched_new.init_batcher_task(sched_new.clone(), &lamellae);
        // what a panic uses to shut this world down (`force_shutdown_world`); `build` runs once per process
        let _ = WORLD_SHUTDOWN.set(WorldShutdown {
            panic: panic.clone(),
            scheduler: Arc::downgrade(&sched_new),
            lamellae: Arc::downgrade(&lamellae),
        });
        trace!(target:"lamellae_debug", "lamellae initialized lamellae cnt {:?} ", Arc::strong_count(&lamellae));
        // println!("{:?}: init_lamellae", timer.elapsed());

        // timer = std::time::Instant::now();
        let counters = Arc::new(AMCounters::new());
        // println!("{:?}: init_counters", timer.elapsed());

        // timer = std::time::Instant::now();
        lamellae.comm().barrier();
        // println!("{:?}: lamellae barrier", timer.elapsed());

        // timer = std::time::Instant::now();
        let team_rt = LamellarTeamRT::new(
            num_pes,
            my_pe,
            sched_new.clone(),
            counters.clone(),
            lamellae.clone(),
            panic.clone(),
            // teams.clone(),
        );
        trace!(target:"lamellae_debug", "team_rt created lamellae cnt {:?}", Arc::strong_count(&lamellae));
        // println!("{:?}: init_team_rt", timer.elapsed());

        // timer = std::time::Instant::now();
        let world = LamellarWorld {
            team: ManuallyDrop::new(LamellarTeam::new(None, team_rt.clone(), false)),
            team_rt: ManuallyDrop::new(team_rt.clone()),
            // teams: teams.clone(),
            _counters: counters,
            my_pe,
            num_pes,
            ref_cnt: Arc::new(AtomicUsize::new(1)),
        };
        trace!("world created");
        crate::scheduler::placement::report_threads(my_pe, "world built");
        crate::scheduler::placement::report_threads_later(my_pe);
        // println!("{:?}: init_world", timer.elapsed());

        // timer = std::time::Instant::now();
        LAMELLAES
            .write()
            .insert(lamellae.comm().backend(), lamellae.clone());
        trace!(target:"lamellae_debug", "lamellae inserted into world lamellae cnt {:?} ", Arc::strong_count(&lamellae));
        // println!("{:?}: insert lamellae", timer.elapsed());

        // timer = std::time::Instant::now();
        world.barrier();
        // println!("{:?}: world barrier", timer.elapsed());
        world
    }
}
